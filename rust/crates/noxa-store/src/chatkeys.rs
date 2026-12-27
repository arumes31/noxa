//! Per-scope chat key generation persistence (port of `internal/store/chatkeys.go`).

use noxa_safecast::{i64_to_u16, i64_to_u32};
use time::OffsetDateTime;

use crate::error::Error;
use crate::store::Store;

/// One persisted generation of a scope's chat key (`wrapped` is
/// `nonce[24] || secretbox(key32, KEK)`). `retired_at == None` means current.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeKey {
    pub key_id: u32,
    pub wrapped: Vec<u8>,
    pub kek_id: u16,
    pub created_at: OffsetDateTime,
    pub retired_at: Option<OffsetDateTime>,
}

fn scan_scope_key(row: tokio_postgres::Row, scope: i64) -> Result<ScopeKey, Error> {
    let key_id_raw: i64 = row.get(0);
    let wrapped: Vec<u8> = row.get(1);
    let kek_id_raw: i32 = row.get(2);
    let created_at: OffsetDateTime = row.get(3);
    let retired_at: Option<OffsetDateTime> = row.get(4);

    let key_id = i64_to_u32(key_id_raw).map_err(|err| {
        Error::message(format!(
            "loading scope key for {scope} has invalid key id {key_id_raw}: {err}"
        ))
    })?;
    let kek_id = i64_to_u16(i64::from(kek_id_raw)).map_err(|err| {
        Error::message(format!(
            "loading scope key for {scope} has invalid kek id {kek_id_raw}: {err}"
        ))
    })?;
    Ok(ScopeKey {
        key_id,
        wrapped,
        kek_id,
        created_at,
        retired_at,
    })
}

impl Store {
    /// Reports how many chat scope key generations exist across all scopes.
    pub async fn count_scope_keys(&self) -> Result<i64, Error> {
        let client = self.get_client("counting scope keys").await?;
        let row = client
            .query_one("SELECT count(*) FROM chat_scope_keys", &[])
            .await
            .map_err(|e| Error::database("counting scope keys", e))?;
        Ok(row.get(0))
    }

    /// Allocates the next generation ID for `scope` from `chat_scope_seq`.
    pub async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, Error> {
        let client = self
            .get_client(&format!("allocating scope key id for {scope}"))
            .await?;
        let id: i64 = client
            .query_one(
                "INSERT INTO chat_scope_seq (scope_id, next_key_id) VALUES ($1, 2) \
                 ON CONFLICT (scope_id) DO UPDATE SET next_key_id = chat_scope_seq.next_key_id + 1 \
                 RETURNING next_key_id - 1",
                &[&scope],
            )
            .await
            .map_err(|e| Error::database(format!("allocating scope key id for {scope}"), e))?
            .get(0);
        i64_to_u32(id).map_err(|err| {
            Error::message(format!(
                "allocating scope key id for {scope} returned invalid id {id}: {err}"
            ))
        })
    }

    /// Returns the scope's live generation, or `Ok(None)` when the scope has none.
    pub async fn current_scope_key(&self, scope: i64) -> Result<Option<ScopeKey>, Error> {
        let client = self
            .get_client(&format!("loading scope key for {scope}"))
            .await?;
        let row = client
            .query_opt(
                "SELECT key_id, wrapped_key, kek_id, created_at, retired_at \
                 FROM chat_scope_keys WHERE scope_id = $1 AND retired_at IS NULL",
                &[&scope],
            )
            .await
            .map_err(|e| Error::database(format!("loading scope key for {scope}"), e))?;
        row.map(|r| scan_scope_key(r, scope)).transpose()
    }

    /// Returns one archival generation, or `Ok(None)` when unknown.
    pub async fn get_scope_key(&self, scope: i64, key_id: u32) -> Result<Option<ScopeKey>, Error> {
        let key_id_i64 = i64::from(key_id);
        let client = self
            .get_client(&format!("loading scope key for {scope}"))
            .await?;
        let row = client
            .query_opt(
                "SELECT key_id, wrapped_key, kek_id, created_at, retired_at \
                 FROM chat_scope_keys WHERE scope_id = $1 AND key_id = $2",
                &[&scope, &key_id_i64],
            )
            .await
            .map_err(|e| Error::database(format!("loading scope key for {scope}"), e))?;
        row.map(|r| scan_scope_key(r, scope)).transpose()
    }

    /// Stores a generation as the scope's current key. A primary-key conflict
    /// is returned as an error, never swallowed.
    pub async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), Error> {
        let key_id_i64 = i64::from(key_id);
        let kek_id_i32 = i32::from(kek_id);
        let client = self
            .get_client(&format!("inserting scope key {scope}/{key_id}"))
            .await?;
        client
            .execute(
                "INSERT INTO chat_scope_keys (scope_id, key_id, wrapped_key, kek_id) \
                 VALUES ($1, $2, $3, $4)",
                &[&scope, &key_id_i64, &wrapped, &kek_id_i32],
            )
            .await
            .map_err(|e| Error::database(format!("inserting scope key {scope}/{key_id}"), e))?;
        Ok(())
    }

    /// Retires the scope's current generation and installs a new one in a
    /// single transaction.
    pub async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), Error> {
        let key_id_i64 = i64::from(new_key_id);
        let kek_id_i32 = i32::from(kek_id);
        let mut client = self
            .get_client(&format!("beginning scope key rotation for {scope}"))
            .await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database(format!("beginning scope key rotation for {scope}"), e))?;

        let body_res: Result<(), Error> = async {
            tx.execute(
                "UPDATE chat_scope_keys SET retired_at = NOW() \
                 WHERE scope_id = $1 AND retired_at IS NULL",
                &[&scope],
            )
            .await
            .map_err(|e| Error::database(format!("retiring scope key for {scope}"), e))?;

            tx.execute(
                "INSERT INTO chat_scope_keys (scope_id, key_id, wrapped_key, kek_id) \
                 VALUES ($1, $2, $3, $4)",
                &[&scope, &key_id_i64, &wrapped, &kek_id_i32],
            )
            .await
            .map_err(|e| Error::database(format!("inserting scope key {scope}/{new_key_id}"), e))?;
            Ok(())
        }
        .await;

        if let Err(err) = body_res {
            let _ = tx.rollback().await;
            return Err(err);
        }
        tx.commit().await.map_err(|e| {
            Error::database(format!("committing scope key rotation for {scope}"), e)
        })?;
        Ok(())
    }
}
