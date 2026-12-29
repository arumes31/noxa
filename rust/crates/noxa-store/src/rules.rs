//! Server rules acceptance persistence (`internal/rules/rules.go` +
//! `015_server_rules.sql`).

use noxa_rules::{Acceptance, Settings, StoreError};

use crate::error::Error;
use crate::store::Store;

impl Store {
    /// Returns the rules hash accepted by `user_id`, or `None` if the user has
    /// never accepted any wording.
    pub async fn rules_accepted(&self, user_id: i64) -> Result<Option<String>, Error> {
        let client = self.get_client("querying server_rules_acceptance").await?;
        let row = client
            .query_opt(
                "SELECT rules_hash FROM server_rules_acceptance WHERE user_id = $1",
                &[&user_id],
            )
            .await
            .map_err(|e| Error::database("querying server_rules_acceptance", e))?;
        Ok(row.map(|r| r.get::<_, String>(0)))
    }

    /// Records that `user_id` accepted `hash`, replacing any older wording.
    pub async fn accept_rules(&self, user_id: i64, hash: &str) -> Result<(), Error> {
        let client = self.get_client("upserting server_rules_acceptance").await?;
        client
            .execute(
                "INSERT INTO server_rules_acceptance (user_id, rules_hash, accepted_at) \
                 VALUES ($1, $2, NOW()) \
                 ON CONFLICT (user_id) DO UPDATE \
                 SET rules_hash = EXCLUDED.rules_hash, accepted_at = NOW()",
                &[&user_id, &hash],
            )
            .await
            .map_err(|e| Error::database("upserting server_rules_acceptance", e))?;
        Ok(())
    }

    /// Returns how many users accepted `hash`.
    pub async fn count_rules_acceptance(&self, hash: &str) -> Result<usize, Error> {
        let client = self.get_client("counting server_rules_acceptance").await?;
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM server_rules_acceptance WHERE rules_hash = $1",
                &[&hash],
            )
            .await
            .map_err(|e| Error::database("counting server_rules_acceptance", e))?
            .get(0);
        Ok(usize::try_from(count.max(0)).unwrap_or(usize::MAX))
    }
}

impl Settings for Store {
    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), StoreError> {
        Store::get_server_setting(self, key)
            .await
            .map_err(|e| -> StoreError { Box::new(e) })
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), StoreError> {
        Store::set_server_setting(self, key, value, key_id)
            .await
            .map_err(|e| -> StoreError { Box::new(e) })
    }
}

impl Acceptance for Store {
    async fn accepted(&self, user_id: i64) -> Result<Option<String>, StoreError> {
        self.rules_accepted(user_id)
            .await
            .map_err(|e| -> StoreError { Box::new(e) })
    }

    async fn accept(&self, user_id: i64, hash: &str) -> Result<(), StoreError> {
        self.accept_rules(user_id, hash)
            .await
            .map_err(|e| -> StoreError { Box::new(e) })
    }

    async fn count(&self, hash: &str) -> Result<usize, StoreError> {
        self.count_rules_acceptance(hash)
            .await
            .map_err(|e| -> StoreError { Box::new(e) })
    }
}
