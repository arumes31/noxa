//! Core `roles-v1` policy persistence, preparation, and atomic policy changes
//! (port of `internal/store/roles.go`).

use std::collections::HashMap;

use noxa_authorization::{
    Capability, ChannelPolicy, Error as AuthError, OverrideEffect, Role, RoleChange,
    RoleChangeKind, RoleEvaluator, RoleMember, RoleOverride, RolePolicy, apply_role_change,
    starter_roles,
};
use serde_json::json;
use tokio_postgres::{IsolationLevel, Transaction};

use crate::audit_detail::AuditDetail;
use crate::error::Error;
use crate::role_audit::role_audit_detail;
use crate::role_channels::validate_channel_override_members;
use crate::role_guest::{RoleGuestIdentity, enroll_role_guest};
use crate::store::Store;

pub(crate) const ROLE_PREPARE_LOCK_ID: i64 = 723_947_203_110;

impl Store {
    /// Reads one consistent `roles-v1` policy snapshot (including the channel
    /// tree) inside a `REPEATABLE READ` read-only transaction.
    pub async fn role_policy(&self) -> Result<RolePolicy, Error> {
        let mut client = self.get_client("reading role policy").await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| Error::database("beginning role policy read", e))?;

        let policy = match read_role_policy(&tx, false).await {
            Ok(p) => p,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing role policy read", e))?;
        Ok(policy)
    }

    /// Stages an explicitly selected owner, an empty `@everyone` baseline, and
    /// unassigned starter roles without activating the model or admitting users.
    pub async fn prepare_role_policy(&self, owner_id: i64) -> Result<RolePolicy, Error> {
        if owner_id < 1 {
            return Err(Error::Authorization(AuthError::RoleInvalid(None)));
        }
        let mut client = self.get_client("preparing role policy").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning prepare role policy", e))?;

        let body_res: Result<RolePolicy, Error> = async {
            tx.execute(
                "SELECT pg_advisory_xact_lock($1)",
                &[&ROLE_PREPARE_LOCK_ID],
            )
            .await
            .map_err(|e| Error::database("locking role policy preparation", e))?;

            let exists: bool = tx
                .query_one("SELECT EXISTS(SELECT 1 FROM authorization_config)", &[])
                .await
                .map_err(|e| Error::database("checking authorization_config", e))?
                .get(0);
            if exists {
                return Err(Error::Authorization(AuthError::RoleConflict));
            }

            tx.batch_execute(
                "LOCK TABLE auth_roles, auth_channel_access IN SHARE ROW EXCLUSIVE MODE",
            )
            .await
            .map_err(|e| Error::database("locking role staging tables", e))?;

            let orphan_exists: bool = tx
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM auth_roles) OR EXISTS(SELECT 1 FROM auth_channel_access)",
                    &[],
                )
                .await
                .map_err(|e| Error::database("checking orphan role staging", e))?
                .get(0);
            if orphan_exists {
                return Err(Error::Authorization(AuthError::RoleConflict));
            }

            tx.batch_execute("LOCK TABLE channels IN SHARE MODE")
                .await
                .map_err(|e| Error::database("locking channels table", e))?;

            let everyone_id: i64 = tx
                .query_one(
                    "INSERT INTO auth_roles(name, position) VALUES('@everyone', 0) RETURNING id",
                    &[],
                )
                .await
                .map_err(|e| Error::database("creating @everyone role", e))?
                .get(0);

            for role in starter_roles() {
                let pos = i32::try_from(role.position)
                    .map_err(|_| Error::Authorization(AuthError::RoleInvalid(None)))?;
                let role_id: i64 = tx
                    .query_one(
                        "INSERT INTO auth_roles(name, position) VALUES($1, $2) RETURNING id",
                        &[&role.name, &pos],
                    )
                    .await
                    .map_err(|e| Error::database("creating starter role", e))?
                    .get(0);
                if !role.permissions.is_empty() {
                    let caps: Vec<&str> = role.permissions.iter().map(Capability::as_str).collect();
                    tx.execute(
                        "INSERT INTO auth_role_grants(role_id, capability) \
                         SELECT $1, UNNEST($2::text[])",
                        &[&role_id, &caps],
                    )
                    .await
                    .map_err(|e| Error::database("inserting starter role grants", e))?;
                }
            }

            tx.execute(
                "INSERT INTO authorization_config(revision, owner_id, everyone_role_id) \
                 VALUES(1, $1, $2)",
                &[&owner_id, &everyone_id],
            )
            .await
            .map_err(|e| Error::database("inserting authorization_config", e))?;

            tx.execute(
                "INSERT INTO auth_channel_access(channel_id) SELECT id FROM channels",
                &[],
            )
            .await
            .map_err(|e| Error::database("seeding channel access rows", e))?;

            tx.execute(
                "INSERT INTO auth_channel_role_overrides(channel_id, role_id, capability, effect) \
                 SELECT id, $1, 'view_channel', 'deny' FROM channels",
                &[&everyone_id],
            )
            .await
            .map_err(|e| Error::database("seeding default channel deny overrides", e))?;

            let policy = read_role_policy(&tx, false).await?;
            let mut detail = AuditDetail::new(policy.revision, Vec::new());
            detail.after = Some(json!({ "owner_id": policy.owner_id }));
            append_role_audit(&tx, owner_id, "prepare", &detail).await?;
            Ok(policy)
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
            .map_err(|e| Error::database("committing prepare role policy", e))?;
        Ok(policy)
    }

    /// Serializes policy writers on the `authorization_config` row, validates
    /// permissions/hierarchy/revision, persists the diff, and records the
    /// audit entry in one transaction.
    pub async fn change_role_policy(
        &self,
        actor_id: i64,
        change: RoleChange,
    ) -> Result<RolePolicy, Error> {
        self.change_role_policy_inner(actor_id, change, None).await
    }

    pub(crate) async fn change_role_policy_inner(
        &self,
        actor_id: i64,
        mut change: RoleChange,
        mut guest: Option<&mut RoleGuestIdentity>,
    ) -> Result<RolePolicy, Error> {
        let mut client = self.get_client("changing role policy").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning change role policy", e))?;

        let body_res: Result<RolePolicy, Error> = async {
            let before = read_role_policy(&tx, true).await?;

            if let Some(ref mut guest_ident) = guest {
                let eval = RoleEvaluator::new(before.clone())
                    .map_err(|e| Error::Authorization(AuthError::from(e)))?;
                if !eval
                    .evaluate(actor_id, 0, &Capability::MANAGE_ROLES)
                    .allowed
                {
                    return Err(Error::Authorization(AuthError::RoleForbidden));
                }
                enroll_role_guest(&tx, guest_ident, &mut change).await?;
            }

            if change.kind == RoleChangeKind::ROLE_CREATE {
                if change.role.id != 0 {
                    return Err(Error::Authorization(AuthError::RoleInvalid(None)));
                }
                let next_id: i64 = tx
                    .query_one(
                        "SELECT nextval(pg_get_serial_sequence('auth_roles', 'id'))",
                        &[],
                    )
                    .await
                    .map_err(|e| Error::database("allocating auth_roles id", e))?
                    .get(0);
                change.role.id = next_id;
            }

            let after = apply_role_change(&before, actor_id, change.clone())?;

            if change.kind == RoleChangeKind::OWNER_TRANSFER {
                let row = tx
                    .query_opt(
                        "SELECT id FROM users WHERE id = $1 FOR KEY SHARE",
                        &[&after.owner_id],
                    )
                    .await
                    .map_err(|e| Error::database("verifying transfer owner", e))?;
                if row.is_none() {
                    return Err(Error::Authorization(AuthError::RoleInvalid(None)));
                }
            }

            write_role_policy(&tx, &before, &after).await?;
            let audit = role_audit_detail(&before, &after, &change);
            append_role_audit(&tx, actor_id, change.kind.as_str(), &audit).await?;

            let persisted = read_role_policy(&tx, false).await?;
            Ok(persisted)
        }
        .await;

        let persisted = match body_res {
            Ok(p) => p,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing change role policy", e))?;
        Ok(persisted)
    }
}

pub(crate) async fn read_role_policy(
    tx: &Transaction<'_>,
    lock: bool,
) -> Result<RolePolicy, Error> {
    let query = if lock {
        "SELECT revision, owner_id, everyone_role_id, COALESCE(default_member_role_id, 0) \
         FROM authorization_config WHERE singleton FOR UPDATE"
    } else {
        "SELECT revision, owner_id, everyone_role_id, COALESCE(default_member_role_id, 0) \
         FROM authorization_config WHERE singleton"
    };
    let row = tx
        .query_opt(query, &[])
        .await
        .map_err(|e| Error::database("reading authorization_config", e))?;
    let Some(row) = row else {
        return Err(Error::Authorization(AuthError::RolesNotConfigured));
    };

    let mut policy = RolePolicy {
        revision: row.get(0),
        owner_id: row.get(1),
        everyone_id: row.get(2),
        default_member_role_id: row.get(3),
        roles: Vec::new(),
        members: Vec::new(),
        channels: Vec::new(),
    };

    let mut role_index: HashMap<i64, usize> = HashMap::new();
    let role_rows = tx
        .query(
            "SELECT id, name, position, color, icon, hoist, mentionable, \
                    deletion_protected, icon_image \
             FROM auth_roles ORDER BY position",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading auth_roles", e))?;
    for r in role_rows {
        let id: i64 = r.get(0);
        let pos: i32 = r.get(2);
        let icon_image_raw: String = r.get(8);
        let icon_image = if icon_image_raw.is_empty() {
            None
        } else {
            Some(icon_image_raw)
        };
        role_index.insert(id, policy.roles.len());
        policy.roles.push(Role {
            id,
            name: r.get(1),
            position: i64::from(pos),
            color: r.get(3),
            icon: r.get(4),
            icon_image,
            hoist: r.get(5),
            mentionable: r.get(6),
            deletion_protected: r.get(7),
            permissions: Vec::new(),
        });
    }

    let grant_rows = tx
        .query(
            "SELECT role_id, capability FROM auth_role_grants ORDER BY role_id, capability",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading auth_role_grants", e))?;
    for r in grant_rows {
        let role_id: i64 = r.get(0);
        let cap: String = r.get(1);
        let Some(&idx) = role_index.get(&role_id) else {
            return Err(Error::message("grant references missing role"));
        };
        policy.roles[idx].permissions.push(Capability::from(cap));
    }

    let member_rows = tx
        .query(
            "SELECT user_id, role_id FROM auth_member_roles ORDER BY user_id, role_id",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading auth_member_roles", e))?;
    for r in member_rows {
        let user_id: i64 = r.get(0);
        let role_id: i64 = r.get(1);
        if policy.members.last().is_none_or(|m| m.user_id != user_id) {
            policy.members.push(RoleMember {
                user_id,
                role_ids: Vec::new(),
            });
        }
        policy
            .members
            .last_mut()
            .expect("pushed above")
            .role_ids
            .push(role_id);
    }

    let mut channel_index: HashMap<i64, usize> = HashMap::new();
    let ch_rows = tx
        .query(
            "SELECT a.channel_id, COALESCE(c.parent_id, 0), a.synced, c.system_kind \
             FROM auth_channel_access a \
             JOIN channels c ON c.id = a.channel_id \
             ORDER BY a.channel_id",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading auth_channel_access", e))?;
    for r in ch_rows {
        let channel_id: i64 = r.get(0);
        channel_index.insert(channel_id, policy.channels.len());
        policy.channels.push(ChannelPolicy {
            channel_id,
            parent_id: r.get(1),
            synced: r.get(2),
            system_kind: r.get(3),
            overrides: Vec::new(),
        });
    }

    let ov_rows = tx
        .query(
            "SELECT channel_id, role_id, 0::bigint, capability, effect \
             FROM auth_channel_role_overrides \
             UNION ALL \
             SELECT channel_id, 0::bigint, user_id, capability, effect \
             FROM auth_channel_member_overrides \
             ORDER BY 1, 2, 3, 4",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading channel overrides", e))?;
    for r in ov_rows {
        let channel_id: i64 = r.get(0);
        let Some(&idx) = channel_index.get(&channel_id) else {
            return Err(Error::message("override references missing channel policy"));
        };
        let cap: String = r.get(3);
        let eff: String = r.get(4);
        policy.channels[idx].overrides.push(RoleOverride {
            role_id: r.get(1),
            user_id: r.get(2),
            capability: Capability::from(cap),
            effect: OverrideEffect::from(eff),
        });
    }

    if let Err(err) = RoleEvaluator::new(policy.clone()) {
        return Err(Error::StoredRolePolicyInvalid(AuthError::from(err)));
    }
    Ok(policy)
}

pub(crate) async fn write_role_policy(
    tx: &Transaction<'_>,
    before: &RolePolicy,
    after: &RolePolicy,
) -> Result<(), Error> {
    validate_role_policy_subjects(tx, before, after).await?;

    let mut old_roles: HashMap<i64, &Role> = before.roles.iter().map(|r| (r.id, r)).collect();
    for r in &after.roles {
        let old = old_roles.remove(&r.id);
        if old.is_some_and(|o| o == r) {
            continue;
        }
        let pos = i32::try_from(r.position)
            .map_err(|_| Error::Authorization(AuthError::RoleInvalid(None)))?;
        let icon_image = r.icon_image.as_deref().unwrap_or("");
        tx.execute(
            "INSERT INTO auth_roles(id, name, position, color, icon, hoist, mentionable, deletion_protected, icon_image) \
             VALUES($1, $2, $3, $4, $5, $6, $7, $8, $9) \
             ON CONFLICT(id) DO UPDATE SET \
                name = EXCLUDED.name, \
                position = EXCLUDED.position, \
                color = EXCLUDED.color, \
                icon = EXCLUDED.icon, \
                hoist = EXCLUDED.hoist, \
                mentionable = EXCLUDED.mentionable, \
                deletion_protected = EXCLUDED.deletion_protected, \
                icon_image = EXCLUDED.icon_image",
            &[
                &r.id,
                &r.name,
                &pos,
                &r.color,
                &r.icon,
                &r.hoist,
                &r.mentionable,
                &r.deletion_protected,
                &icon_image,
            ],
        )
        .await
        .map_err(|e| Error::database("upserting auth_roles", e))?;

        if old.is_some_and(|o| o.permissions == r.permissions) {
            continue;
        }
        tx.execute("DELETE FROM auth_role_grants WHERE role_id = $1", &[&r.id])
            .await
            .map_err(|e| Error::database("clearing auth_role_grants", e))?;
        if !r.permissions.is_empty() {
            let caps: Vec<&str> = r.permissions.iter().map(Capability::as_str).collect();
            tx.execute(
                "INSERT INTO auth_role_grants(role_id, capability) \
                 SELECT $1, UNNEST($2::text[])",
                &[&r.id, &caps],
            )
            .await
            .map_err(|e| Error::database("inserting auth_role_grants", e))?;
        }
    }

    for id in old_roles.keys() {
        tx.execute("DELETE FROM auth_roles WHERE id = $1", &[id])
            .await
            .map_err(|e| Error::database("deleting auth_roles", e))?;
    }

    let mut old_members: HashMap<i64, &[i64]> = before
        .members
        .iter()
        .map(|m| (m.user_id, m.role_ids.as_slice()))
        .collect();
    for m in &after.members {
        let old = old_members.remove(&m.user_id);
        if old.is_some_and(|o| o == m.role_ids.as_slice()) {
            continue;
        }
        tx.execute(
            "DELETE FROM auth_member_roles WHERE user_id = $1",
            &[&m.user_id],
        )
        .await
        .map_err(|e| Error::database("clearing auth_member_roles", e))?;
        if !m.role_ids.is_empty() {
            tx.execute(
                "INSERT INTO auth_member_roles(user_id, role_id) \
                 SELECT $1, unnest($2::bigint[])",
                &[&m.user_id, &m.role_ids],
            )
            .await
            .map_err(|e| Error::database("inserting auth_member_roles", e))?;
        }
    }
    for id in old_members.keys() {
        tx.execute("DELETE FROM auth_member_roles WHERE user_id = $1", &[id])
            .await
            .map_err(|e| Error::database("deleting auth_member_roles", e))?;
    }

    let old_channels: HashMap<i64, &ChannelPolicy> = before
        .channels
        .iter()
        .map(|ch| (ch.channel_id, ch))
        .collect();
    for ch in &after.channels {
        if old_channels
            .get(&ch.channel_id)
            .is_some_and(|old| *old == ch)
        {
            continue;
        }
        tx.execute(
            "INSERT INTO auth_channel_access(channel_id, synced) VALUES($1, $2) \
             ON CONFLICT(channel_id) DO UPDATE SET synced = EXCLUDED.synced",
            &[&ch.channel_id, &ch.synced],
        )
        .await
        .map_err(|e| Error::database("upserting auth_channel_access", e))?;
        tx.execute(
            "DELETE FROM auth_channel_role_overrides WHERE channel_id = $1",
            &[&ch.channel_id],
        )
        .await
        .map_err(|e| Error::database("clearing auth_channel_role_overrides", e))?;
        tx.execute(
            "DELETE FROM auth_channel_member_overrides WHERE channel_id = $1",
            &[&ch.channel_id],
        )
        .await
        .map_err(|e| Error::database("clearing auth_channel_member_overrides", e))?;

        let mut role_ids: Vec<i64> = Vec::new();
        let mut role_caps: Vec<&str> = Vec::new();
        let mut role_effects: Vec<&str> = Vec::new();
        let mut member_ids: Vec<i64> = Vec::new();
        let mut member_caps: Vec<&str> = Vec::new();
        let mut member_effects: Vec<&str> = Vec::new();

        for o in &ch.overrides {
            if o.role_id != 0 {
                role_ids.push(o.role_id);
                role_caps.push(o.capability.as_str());
                role_effects.push(o.effect.as_str());
            } else {
                member_ids.push(o.user_id);
                member_caps.push(o.capability.as_str());
                member_effects.push(o.effect.as_str());
            }
        }

        if !role_ids.is_empty() {
            tx.execute(
                "INSERT INTO auth_channel_role_overrides(channel_id, role_id, capability, effect) \
                 SELECT $1, unnest($2::bigint[]), unnest($3::text[]), unnest($4::text[])",
                &[&ch.channel_id, &role_ids, &role_caps, &role_effects],
            )
            .await
            .map_err(|e| Error::database("inserting auth_channel_role_overrides", e))?;
        }
        if !member_ids.is_empty() {
            tx.execute(
                "INSERT INTO auth_channel_member_overrides(channel_id, user_id, capability, effect) \
                 SELECT $1, unnest($2::bigint[]), unnest($3::text[]), unnest($4::text[])",
                &[&ch.channel_id, &member_ids, &member_caps, &member_effects],
            )
            .await
            .map_err(|e| Error::database("inserting auth_channel_member_overrides", e))?;
        }
    }

    tx.execute(
        "UPDATE authorization_config \
         SET revision = $1, default_member_role_id = NULLIF($2::bigint, 0), owner_id = $3 \
         WHERE singleton",
        &[
            &after.revision,
            &after.default_member_role_id,
            &after.owner_id,
        ],
    )
    .await
    .map_err(|e| Error::database("updating authorization_config", e))?;
    Ok(())
}

async fn validate_role_policy_subjects(
    tx: &Transaction<'_>,
    before: &RolePolicy,
    after: &RolePolicy,
) -> Result<(), Error> {
    let old_members: HashMap<i64, &[i64]> = before
        .members
        .iter()
        .map(|m| (m.user_id, m.role_ids.as_slice()))
        .collect();
    let mut overrides: Vec<RoleOverride> = Vec::new();
    for m in &after.members {
        if old_members
            .get(&m.user_id)
            .is_some_and(|old| *old == m.role_ids.as_slice())
        {
            continue;
        }
        overrides.push(RoleOverride {
            user_id: m.user_id,
            ..RoleOverride::default()
        });
    }
    let old_channels: HashMap<i64, &ChannelPolicy> = before
        .channels
        .iter()
        .map(|ch| (ch.channel_id, ch))
        .collect();
    for ch in &after.channels {
        if old_channels
            .get(&ch.channel_id)
            .is_some_and(|old| *old == ch)
        {
            continue;
        }
        overrides.extend(ch.overrides.iter().cloned());
    }
    validate_channel_override_members(tx, &overrides).await
}

pub(crate) async fn append_role_audit(
    tx: &Transaction<'_>,
    actor_id: i64,
    action: &str,
    entry: &AuditDetail,
) -> Result<(), Error> {
    let detail = serde_json::to_string(entry)
        .map_err(|e| Error::message(format!("encoding role audit detail: {e}")))?;
    let full_action = format!("roles.{action}");
    let affected = tx
        .execute(
            "INSERT INTO audit_log(actor_unique_id, action, target, detail, scope_channel_ids) \
             SELECT unique_id, $2, 'authorization', $3, $4 FROM users WHERE id = $1",
            &[&actor_id, &full_action, &detail, &entry.channels],
        )
        .await
        .map_err(|e| Error::database("appending role audit", e))?;
    if affected != 1 {
        return Err(Error::message("role audit actor does not exist"));
    }
    Ok(())
}
