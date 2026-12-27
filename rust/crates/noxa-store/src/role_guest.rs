//! Atomic guest identity enrollment during first role assignment (port of
//! `internal/store/role_guest.go`).

use noxa_authorization::{Error as AuthError, RoleChange, RoleChangeKind, RolePolicy};
use tokio_postgres::Transaction;

use crate::error::Error;
use crate::store::Store;

pub(crate) struct RoleGuestIdentity {
    pub unique_id: String,
    pub public_key: String,
    pub nickname: String,
    pub user_id: i64,
}

impl Store {
    /// Atomically enrolls an explicitly selected key-verified guest identity
    /// and applies its first `MEMBER_ROLES_SET` change in one transaction.
    pub async fn assign_guest_roles(
        &self,
        actor_id: i64,
        unique_id: &str,
        public_key: &str,
        nickname: &str,
        mut change: RoleChange,
    ) -> Result<(RolePolicy, i64), Error> {
        if change.kind != RoleChangeKind::MEMBER_ROLES_SET
            || change.user_id != 0
            || change.member_unique_id != unique_id
            || unique_id.is_empty()
            || public_key.is_empty()
            || change.role_ids.is_empty()
        {
            return Err(Error::Authorization(AuthError::RoleInvalid(None)));
        }
        let mut guest = RoleGuestIdentity {
            unique_id: unique_id.to_owned(),
            public_key: public_key.to_owned(),
            nickname: nickname.to_owned(),
            user_id: 0,
        };
        change.member_unique_id.clear();
        let policy = self
            .change_role_policy_inner(actor_id, change, Some(&mut guest))
            .await?;
        Ok((policy, guest.user_id))
    }
}

pub(crate) async fn enroll_role_guest(
    tx: &Transaction<'_>,
    guest: &mut RoleGuestIdentity,
    change: &mut RoleChange,
) -> Result<(), Error> {
    let res = tx
        .query_opt(
            "INSERT INTO users(unique_id, public_key, identity_display_name) \
             VALUES($1, $2, $3) ON CONFLICT(unique_id) DO NOTHING RETURNING id",
            &[&guest.unique_id, &guest.public_key, &guest.nickname],
        )
        .await;
    match res {
        Ok(Some(row)) => {
            guest.user_id = row.get(0);
            change.user_id = guest.user_id;
            Ok(())
        }
        Ok(None) => Err(Error::Authorization(AuthError::RoleInvalid(None))),
        Err(err) => {
            if err.as_db_error().is_some_and(|db| {
                db.code().code() == "23505"
                    && db.constraint() == Some("idx_users_public_key_unique")
            }) {
                return Err(Error::Authorization(AuthError::RoleInvalid(None)));
            }
            Err(Error::database("enrolling role guest", err))
        }
    }
}
