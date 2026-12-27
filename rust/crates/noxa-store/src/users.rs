//! User registration with atomic default-role assignment and integration flags
//! (port of `internal/store/users.go`).

use crate::error::Error;
use crate::store::Store;

impl Store {
    /// Creates one account and, when `roles-v1` is active, assigns the
    /// configured default member role in the same transaction.
    pub async fn register_user_with_default_role(
        &self,
        unique_id: &str,
        nickname: &str,
        password_hash: &str,
        public_key: &str,
    ) -> Result<i64, Error> {
        self.register_user_with_flags(
            unique_id,
            nickname,
            password_hash,
            public_key,
            false,
            false,
            None,
        )
        .await
    }

    /// Creates an account, assigns the configured default role (when active),
    /// and sets optional bot/integration flags and scope ceiling atomically
    /// in one transaction.
    ///
    /// Passing `scopes = None` leaves `integration_scopes` as SQL `NULL` (no
    /// ceiling); passing `Some(&[])` stores an empty array `'{}'` (allows
    /// nothing) when `integration == true`.
    #[expect(clippy::too_many_arguments)]
    pub async fn register_user_with_flags(
        &self,
        unique_id: &str,
        nickname: &str,
        password_hash: &str,
        public_key: &str,
        is_bot: bool,
        integration: bool,
        scopes: Option<&[String]>,
    ) -> Result<i64, Error> {
        let mut client = self.get_client("beginning user registration").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning user registration", e))?;

        let body_res: Result<i64, Error> = async {
            let row = tx
                .query_opt(
                    "SELECT active, default_member_role_id \
                     FROM authorization_config WHERE singleton FOR SHARE",
                    &[],
                )
                .await
                .map_err(|e| Error::database("reading registration role policy", e))?;

            let (active, default_role): (bool, Option<i64>) = match row {
                Some(r) => (r.get(0), r.get(1)),
                None => (false, None),
            };

            let ceiling: Option<&[String]> = if integration { scopes } else { None };
            let user_row = tx
                .query_one(
                    "INSERT INTO users(unique_id, nickname, password_hash, public_key, \
                     public_key_proven, is_bot, integration_enabled, integration_scopes, created_at) \
                     VALUES($1, $2, $3, $4, FALSE, $5, $6, $7, NOW()) RETURNING id",
                    &[
                        &unique_id,
                        &nickname,
                        &password_hash,
                        &public_key,
                        &is_bot,
                        &integration,
                        &ceiling,
                    ],
                )
                .await
                .map_err(|e| Error::database("", e))?;
            let user_id: i64 = user_row.get(0);

            if active && let Some(role_id) = default_role {
                tx.execute(
                    "INSERT INTO auth_member_roles(user_id, role_id) VALUES($1, $2)",
                    &[&user_id, &role_id],
                )
                .await
                .map_err(|e| Error::database("assigning default member role", e))?;
            }
            Ok(user_id)
        }
        .await;

        let user_id = match body_res {
            Ok(id) => id,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };

        tx.commit()
            .await
            .map_err(|e| Error::database("committing user registration", e))?;
        Ok(user_id)
    }
}
