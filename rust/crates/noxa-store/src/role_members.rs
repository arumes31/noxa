//! Bounded role-member roster pagination inside a single `REPEATABLE READ`
//! snapshot (port of `internal/store/role_members.go`).

use noxa_authorization::{
    Capability, Error as AuthError, MemberIdentity, MemberPage, MemberQuery, RoleEvaluator,
};
use tokio_postgres::IsolationLevel;

use crate::error::Error;
use crate::files::like_escape;
use crate::roles::read_role_policy;
use crate::store::Store;

impl Store {
    /// Returns a bounded page (up to 100 entries) of registered identities
    /// authorized against the exact `query.expected_revision` snapshot.
    pub async fn role_members(
        &self,
        actor_id: i64,
        query: &MemberQuery,
    ) -> Result<MemberPage, Error> {
        if query.after_id < 0 || query.channel_id < 0 || query.search.len() > 100 {
            return Err(Error::Authorization(AuthError::RoleInvalid(None)));
        }
        let mut client = self.get_client("listing role members").await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| Error::database("beginning role members query", e))?;

        let body_res: Result<MemberPage, Error> = async {
            let policy = read_role_policy(&tx, false).await?;
            let eval = RoleEvaluator::new(policy.clone())
                .map_err(|e| Error::Authorization(AuthError::from(e)))?;

            let cap = if query.channel_id != 0 {
                &Capability::MANAGE_CHANNEL_ACCESS
            } else {
                &Capability::MANAGE_ROLES
            };
            if actor_id < 1 || !eval.evaluate(actor_id, query.channel_id, cap).allowed {
                return Err(Error::Authorization(AuthError::RoleForbidden));
            }
            if policy.revision != query.expected_revision {
                return Err(Error::Authorization(AuthError::RoleConflict));
            }

            let search = query.search.trim();
            let rows = if search.is_empty() {
                tx.query(
                    "SELECT id, unique_id, COALESCE(identity_display_name, nickname, '') \
                     FROM users WHERE id > $1 ORDER BY id LIMIT 101",
                    &[&query.after_id],
                )
                .await
            } else {
                let pattern = format!("%{}%", like_escape(search));
                tx.query(
                    "SELECT id, unique_id, COALESCE(identity_display_name, nickname, '') \
                     FROM users \
                     WHERE id > $1 AND (nickname ILIKE $2 OR identity_display_name ILIKE $2 OR unique_id ILIKE $2) \
                     ORDER BY id LIMIT 101",
                    &[&query.after_id, &pattern],
                )
                .await
            }
            .map_err(|e| Error::database("querying role members", e))?;

            let mut page = MemberPage {
                revision: policy.revision,
                entries: Vec::with_capacity(rows.len().min(100)),
                more: false,
            };
            for row in rows {
                let user_id: i64 = row.get(0);
                let role_ids = match policy
                    .members
                    .binary_search_by_key(&user_id, |m| m.user_id)
                {
                    Ok(idx) => policy.members[idx].role_ids.clone(),
                    Err(_) => Vec::new(),
                };
                page.entries.push(MemberIdentity {
                    user_id,
                    unique_id: row.get(1),
                    nickname: row.get(2),
                    role_ids,
                    manageable: eval.can_manage_member(actor_id, user_id),
                });
            }
            if page.entries.len() > 100 {
                page.more = true;
                page.entries.truncate(100);
            }
            Ok(page)
        }
        .await;

        let page = match body_res {
            Ok(p) => p,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing role members query", e))?;
        Ok(page)
    }
}
