//! Active policy reads and atomic `roles-v1` activation with scope-key
//! rotation (port of `internal/store/role_activation.go`).

use noxa_authorization::{
    Capability, Error as AuthError, OverrideEffect, RolePolicy, starter_roles,
};
use noxa_safecast::i64_to_u32;
use serde_json::json;
use tokio_postgres::IsolationLevel;

use crate::audit_detail::AuditDetail;
use crate::error::Error;
use crate::roles::{ROLE_PREPARE_LOCK_ID, append_role_audit, read_role_policy};
use crate::store::Store;

/// Result of [`Store::activate_prepared_role_policy`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleActivationResult {
    pub policy: RolePolicy,
    pub rotated_scopes: usize,
}

impl Store {
    /// Returns a serving policy only after activation has committed.
    /// Prepared or interrupted setup state returns `RolesInactive` or
    /// `RolesNotConfigured`.
    pub async fn active_role_policy(&self) -> Result<RolePolicy, Error> {
        let mut client = self.get_client("reading active role policy").await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| Error::database("beginning active role policy read", e))?;

        let body_res: Result<RolePolicy, Error> = async {
            let row = tx
                .query_opt(
                    "SELECT active FROM authorization_config WHERE singleton",
                    &[],
                )
                .await
                .map_err(|e| Error::database("checking authorization active flag", e))?;
            let Some(row) = row else {
                return Err(Error::Authorization(AuthError::RolesNotConfigured));
            };
            let active: bool = row.get(0);
            if !active {
                return Err(Error::Authorization(AuthError::RolesInactive));
            }
            read_role_policy(&tx, false).await
        }
        .await;

        let policy = match body_res {
            Ok(p) => p,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing active role policy read", e))?;
        Ok(policy)
    }

    /// Atomically rotates the current global/channel chat scope keys and
    /// activates a clean prepared `roles-v1` policy for `owner_uid`.
    pub async fn activate_prepared_role_policy<F>(
        &self,
        owner_uid: &str,
        mut new_scope_key: F,
    ) -> Result<RoleActivationResult, Error>
    where
        F: FnMut() -> Result<(u16, Vec<u8>), Error>,
    {
        if owner_uid.trim().is_empty() {
            return Err(Error::RoleSetupOwnerNotFound);
        }
        let mut client = self.get_client("activating role policy").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning role activation", e))?;

        let body_res: Result<RoleActivationResult, Error> = async {
            tx.execute("SELECT pg_advisory_xact_lock($1)", &[&ROLE_PREPARE_LOCK_ID])
                .await
                .map_err(|e| Error::database("locking role activation", e))?;

            tx.batch_execute(
                "LOCK TABLE users, channels, authorization_config, \
                 auth_roles, auth_role_grants, auth_member_roles, auth_channel_access, \
                 auth_channel_role_overrides, auth_channel_member_overrides, \
                 chat_scope_keys, chat_scope_seq IN SHARE ROW EXCLUSIVE MODE",
            )
            .await
            .map_err(|e| Error::database("locking role activation tables", e))?;

            let cfg_row = tx
                .query_opt(
                    "SELECT active FROM authorization_config WHERE singleton FOR UPDATE",
                    &[],
                )
                .await
                .map_err(|e| Error::database("reading authorization_config", e))?;
            let Some(cfg_row) = cfg_row else {
                return Err(Error::Authorization(AuthError::RolesNotConfigured));
            };
            let active: bool = cfg_row.get(0);
            if active {
                return Err(Error::RoleSetupAlreadyActive);
            }

            let owner_row = tx
                .query_opt("SELECT id FROM users WHERE unique_id = $1", &[&owner_uid])
                .await
                .map_err(|e| Error::database("finding activation owner", e))?;
            let Some(owner_row) = owner_row else {
                return Err(Error::RoleSetupOwnerNotFound);
            };
            let owner_id: i64 = owner_row.get(0);

            let policy = read_role_policy(&tx, false).await?;
            if !clean_prepared_role_policy(&policy, owner_id) {
                return Err(Error::RoleSetupNotReady);
            }

            let total_channels: i64 = tx
                .query_one("SELECT count(*) FROM channels", &[])
                .await
                .map_err(|e| Error::database("counting channels", e))?
                .get(0);
            if i64::try_from(policy.channels.len()).unwrap_or(i64::MAX) != total_channels {
                return Err(Error::RoleSetupNotReady);
            }

            let mut scopes: Vec<i64> = vec![0];
            let ch_rows = tx
                .query("SELECT id FROM channels ORDER BY id", &[])
                .await
                .map_err(|e| Error::database("listing channels for activation", e))?;
            for r in ch_rows {
                scopes.push(r.get(0));
            }

            for &scope in &scopes {
                let (kek_id, wrapped) = new_scope_key()?;
                if kek_id == 0 || wrapped.is_empty() {
                    return Err(Error::RoleSetupNotReady);
                }
                let allocated: i64 = tx
                    .query_one(
                        "INSERT INTO chat_scope_seq(scope_id, next_key_id) VALUES($1, 2) \
                         ON CONFLICT(scope_id) DO UPDATE \
                         SET next_key_id = chat_scope_seq.next_key_id + 1 \
                         RETURNING next_key_id - 1",
                        &[&scope],
                    )
                    .await
                    .map_err(|e| Error::database("allocating scope key id", e))?
                    .get(0);
                let key_id = i64_to_u32(allocated).map_err(|e| {
                    Error::message(format!("allocating activation scope key for {scope}: {e}"))
                })?;

                tx.execute(
                    "UPDATE chat_scope_keys SET retired_at = NOW() \
                     WHERE scope_id = $1 AND retired_at IS NULL",
                    &[&scope],
                )
                .await
                .map_err(|e| Error::database("retiring scope key", e))?;

                let key_id_i64 = i64::from(key_id);
                let kek_id_i32 = i32::from(kek_id);
                tx.execute(
                    "INSERT INTO chat_scope_keys(scope_id, key_id, wrapped_key, kek_id) \
                     VALUES($1, $2, $3, $4)",
                    &[&scope, &key_id_i64, &wrapped, &kek_id_i32],
                )
                .await
                .map_err(|e| Error::database("inserting activation scope key", e))?;
            }

            tx.execute(
                "UPDATE authorization_config SET active = TRUE WHERE singleton",
                &[],
            )
            .await
            .map_err(|e| Error::database("activating authorization_config", e))?;

            let mut detail = AuditDetail::new(policy.revision, Vec::new());
            detail.after = Some(json!({
                "owner_id": owner_id,
                "rotated_scopes": scopes.len(),
            }));
            append_role_audit(&tx, owner_id, "activate", &detail).await?;

            Ok(RoleActivationResult {
                policy,
                rotated_scopes: scopes.len(),
            })
        }
        .await;

        let result = match body_res {
            Ok(res) => res,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing role activation", e))?;
        Ok(result)
    }
}

pub(crate) fn clean_prepared_role_policy(p: &RolePolicy, owner_id: i64) -> bool {
    if p.owner_id != owner_id
        || p.default_member_role_id != 0
        || !p.members.is_empty()
        || p.roles.len() != 4
    {
        return false;
    }
    let everyone = &p.roles[0];
    if everyone.id != p.everyone_id
        || everyone.name != "@everyone"
        || everyone.position != 0
        || !everyone.color.is_empty()
        || !everyone.icon.is_empty()
        || !everyone.icon_image.as_deref().unwrap_or("").is_empty()
        || everyone.hoist
        || !everyone.permissions.is_empty()
    {
        return false;
    }
    for (index, expected) in starter_roles().iter().enumerate() {
        let actual = &p.roles[index + 1];
        if actual.name != expected.name
            || actual.position != expected.position
            || actual.color != expected.color
            || actual.icon != expected.icon
            || actual.icon_image.as_deref().unwrap_or("")
                != expected.icon_image.as_deref().unwrap_or("")
            || actual.hoist != expected.hoist
            || !same_capabilities(&actual.permissions, &expected.permissions)
        {
            return false;
        }
    }
    for channel in &p.channels {
        if channel.synced || channel.overrides.len() != 1 {
            return false;
        }
        let ov = &channel.overrides[0];
        if ov.role_id != p.everyone_id
            || ov.user_id != 0
            || ov.capability != Capability::VIEW_CHANNEL
            || ov.effect != OverrideEffect::DENY
        {
            return false;
        }
    }
    true
}

fn same_capabilities(left: &[Capability], right: &[Capability]) -> bool {
    let mut a = left.to_vec();
    let mut b = right.to_vec();
    a.sort();
    b.sort();
    a == b
}
