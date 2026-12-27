//! Atomic `roles-v1` channel tree and settings persistence (port of
//! `internal/store/role_channels.go`).

use std::collections::HashSet;

use noxa_authorization::{
    ChannelChangeKind, ChannelTreeChange, Error as AuthError, RoleEvaluator, RoleOverride,
    RolePolicy, apply_channel_tree_change,
};
use noxa_netproto::valid_identifier_text;
use serde::Serialize;
use tokio_postgres::Transaction;

use crate::audit_detail::AuditDetail;
use crate::error::Error;
use crate::role_audit::{audit_channel, audit_channel_scopes, read_channel_audit_state};
use crate::roles::{append_role_audit, read_role_policy, write_role_policy};
use crate::store::Store;

/// Prepared resource record for creating a channel under `roles-v1`.
/// Kept separate from [`ChannelTreeChange`] so passwords/hashes never enter
/// the policy audit trail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelCreate {
    pub name: String,
    pub topic: String,
    pub order_index: i32,
    pub channel_type: i32,
    pub max_clients: i32,
    pub password_hash: String,
    pub opus_bitrate: i32,
    pub opus_fec: bool,
    pub opus_dtx: bool,
    pub opus_stereo: bool,
    pub description: String,
    pub slow_mode_seconds: i32,
    pub text_only: bool,
}

impl RoleChannelCreate {
    #[must_use]
    pub fn valid(&self) -> bool {
        !self.name.trim().is_empty()
            && self.name.len() <= 255
            && valid_identifier_text(&self.name)
            && (0..=2).contains(&self.channel_type)
            && self.max_clients >= 0
            && (0..=510_000).contains(&self.opus_bitrate)
            && self.slow_mode_seconds >= 0
            && valid_channel_text(&self.topic)
            && valid_channel_text(&self.description)
            && (!self.text_only || (self.channel_type != 0 && self.password_hash.is_empty()))
    }
}

/// Editable channel metadata replaced atomically at an expected policy revision.
/// Field names match Go's `RoleChannelSettings` JSON projection (`password_hash`
/// is always omitted).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RoleChannelSettings {
    #[serde(skip)]
    pub password_hash: Option<String>,
    #[serde(rename = "Name")]
    pub name: String,
    #[serde(rename = "Topic")]
    pub topic: String,
    #[serde(rename = "Description")]
    pub description: String,
    #[serde(rename = "OrderIndex")]
    pub order_index: i32,
    #[serde(rename = "MaxClients")]
    pub max_clients: i32,
    #[serde(rename = "SlowModeSeconds")]
    pub slow_mode_seconds: i32,
    #[serde(rename = "OpusBitrate")]
    pub opus_bitrate: i32,
    #[serde(rename = "OpusFEC")]
    pub opus_fec: bool,
    #[serde(rename = "OpusDTX")]
    pub opus_dtx: bool,
    #[serde(rename = "OpusStereo")]
    pub opus_stereo: bool,
}

impl RoleChannelSettings {
    #[must_use]
    pub fn valid(&self) -> bool {
        let probe = RoleChannelCreate {
            name: self.name.clone(),
            channel_type: 2,
            max_clients: self.max_clients,
            opus_bitrate: self.opus_bitrate,
            ..RoleChannelCreate::default()
        };
        probe.valid()
            && self.slow_mode_seconds >= 0
            && valid_channel_text(&self.topic)
            && valid_channel_text(&self.description)
    }
}

pub(crate) fn valid_channel_text(value: &str) -> bool {
    !value.contains('\0')
}

impl Store {
    /// Updates editable metadata for `channel_id` at `revision`.
    pub async fn edit_role_channel(
        &self,
        actor_id: i64,
        channel_id: i64,
        revision: i64,
        settings: &RoleChannelSettings,
    ) -> Result<RolePolicy, Error> {
        let change = ChannelTreeChange {
            kind: ChannelChangeKind::EDIT,
            channel_id,
            expected_revision: revision,
            ..ChannelTreeChange::default()
        };
        let (policy, _) = self
            .change_role_channel_inner(actor_id, change, None, Some(settings), false)
            .await?;
        Ok(policy)
    }

    /// Commits a channel tree change (`CREATE`, `MOVE`, `DELETE`) and its
    /// access policy as one atomic revision. Returns `(policy, channel_id)`.
    pub async fn change_role_channel(
        &self,
        actor_id: i64,
        change: ChannelTreeChange,
        create: Option<&RoleChannelCreate>,
    ) -> Result<(RolePolicy, i64), Error> {
        self.change_role_channel_inner(actor_id, change, create, None, false)
            .await
    }

    /// Trusted lifecycle maintenance removing an empty temporary leaf channel
    /// at `revision`, auditing under `system:temporary-channel-cleanup`.
    pub async fn prune_temporary_role_channel(
        &self,
        channel_id: i64,
        revision: i64,
    ) -> Result<RolePolicy, Error> {
        let change = ChannelTreeChange {
            kind: ChannelChangeKind::DELETE,
            channel_id,
            expected_revision: revision,
            ..ChannelTreeChange::default()
        };
        let (policy, _) = self
            .change_role_channel_inner(0, change, None, None, true)
            .await?;
        Ok(policy)
    }

    async fn change_role_channel_inner(
        &self,
        actor_id: i64,
        mut change: ChannelTreeChange,
        create: Option<&RoleChannelCreate>,
        settings: Option<&RoleChannelSettings>,
        cleanup: bool,
    ) -> Result<(RolePolicy, i64), Error> {
        if (change.kind == ChannelChangeKind::EDIT) != settings.is_some()
            || settings.is_some_and(|s| !s.valid())
        {
            return Err(Error::Authorization(AuthError::RoleInvalid(None)));
        }
        if change.kind == ChannelChangeKind::CREATE {
            let Some(c) = create else {
                return Err(Error::Authorization(AuthError::RoleInvalid(None)));
            };
            if !c.valid()
                || change.channel_id != 0
                || change.access.channel_id != 0
                || change.temporary != (c.channel_type == 0)
            {
                return Err(Error::Authorization(AuthError::RoleInvalid(None)));
            }
        } else if create.is_some() {
            return Err(Error::Authorization(AuthError::RoleInvalid(None)));
        }

        let mut client = self.get_client("changing role channel").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning role channel change", e))?;

        let body_res: Result<(RolePolicy, i64), Error> = async {
            let rev_row = tx
                .query_opt(
                    "SELECT revision FROM authorization_config WHERE singleton FOR UPDATE",
                    &[],
                )
                .await
                .map_err(|e| Error::database("locking authorization_config", e))?;
            if rev_row.is_none() {
                return Err(Error::Authorization(AuthError::RolesNotConfigured));
            }

            tx.batch_execute("LOCK TABLE channels IN SHARE ROW EXCLUSIVE MODE")
                .await
                .map_err(|e| Error::database("locking channels", e))?;

            let before = read_role_policy(&tx, false).await?;
            let channel_count: i64 = tx
                .query_one("SELECT count(*) FROM channels", &[])
                .await
                .map_err(|e| Error::database("counting channels", e))?
                .get(0);
            if channel_count != i64::try_from(before.channels.len()).unwrap_or(i64::MAX) {
                return Err(Error::Authorization(AuthError::Unavailable(None)));
            }

            if change.kind == ChannelChangeKind::CREATE {
                let next_id: i64 = tx
                    .query_one(
                        "SELECT nextval(pg_get_serial_sequence('channels', 'id'))",
                        &[],
                    )
                    .await
                    .map_err(|e| Error::database("allocating channel id", e))?
                    .get(0);
                change.channel_id = next_id;
                change.access.channel_id = next_id;
            }

            let after = if cleanup {
                prune_temporary_role_policy(&tx, &before, &change).await?
            } else {
                apply_channel_tree_change(&before, actor_id, &change)?
            };

            if change.kind == ChannelChangeKind::CREATE {
                validate_channel_override_members(&tx, &change.access.overrides).await?;
            }

            let old_audit = read_channel_audit_state(&tx, &before, change.channel_id).await?;

            if change.kind == ChannelChangeKind::EDIT {
                let s = settings.expect("validated above");
                tx.execute(
                    "UPDATE channels \
                     SET name = $2, topic = $3, description = $4, order_index = $5, \
                         max_clients = NULLIF($6, 0), slow_mode_seconds = $7, \
                         opus_bitrate = $8, opus_fec = $9, opus_dtx = $10, opus_stereo = $11 \
                     WHERE id = $1",
                    &[
                        &change.channel_id,
                        &s.name,
                        &s.topic,
                        &s.description,
                        &s.order_index,
                        &s.max_clients,
                        &s.slow_mode_seconds,
                        &s.opus_bitrate,
                        &s.opus_fec,
                        &s.opus_dtx,
                        &s.opus_stereo,
                    ],
                )
                .await
                .map_err(|e| Error::database("updating channel settings", e))?;

                if let Some(ref pw) = s.password_hash {
                    let affected = tx
                        .execute(
                            "UPDATE channels SET password_hash = $2 \
                             WHERE id = $1 AND (NOT text_only OR $2 = '')",
                            &[&change.channel_id, pw],
                        )
                        .await
                        .map_err(|e| Error::database("updating channel password", e))?;
                    if affected == 0 {
                        return Err(Error::Authorization(AuthError::RoleInvalid(None)));
                    }
                }
            } else if change.kind == ChannelChangeKind::CREATE {
                let c = create.expect("validated above");
                let ch_type = i16::try_from(c.channel_type)
                    .map_err(|_| Error::Authorization(AuthError::RoleInvalid(None)))?;
                tx.execute(
                    "INSERT INTO channels \
                     (id, parent_id, name, topic, order_index, channel_type, max_clients, \
                      password_hash, created_by, opus_bitrate, opus_fec, opus_dtx, opus_stereo, \
                      description, slow_mode_seconds, text_only) \
                     VALUES($1, NULLIF($2::bigint, 0), $3, $4, $5, $6, NULLIF($7, 0), NULLIF($8, ''), \
                            $9, $10, $11, $12, $13, $14, $15, $16)",
                    &[
                        &change.channel_id,
                        &change.parent_id,
                        &c.name,
                        &c.topic,
                        &c.order_index,
                        &ch_type,
                        &c.max_clients,
                        &c.password_hash,
                        &actor_id,
                        &c.opus_bitrate,
                        &c.opus_fec,
                        &c.opus_dtx,
                        &c.opus_stereo,
                        &c.description,
                        &c.slow_mode_seconds,
                        &c.text_only,
                    ],
                )
                .await
                .map_err(|e| Error::database("inserting channel", e))?;
            } else if change.kind == ChannelChangeKind::MOVE {
                tx.execute(
                    "UPDATE channels SET parent_id = NULLIF($1::bigint, 0), order_index = COALESCE($3, order_index) \
                     WHERE id = $2",
                    &[&change.parent_id, &change.channel_id, &change.order_index],
                )
                .await
                .map_err(|e| Error::database("moving channel", e))?;
            } else if change.kind == ChannelChangeKind::DELETE {
                tx.execute("DELETE FROM channels WHERE id = $1", &[&change.channel_id])
                    .await
                    .map_err(|e| Error::database("deleting channel", e))?;
            } else {
                return Err(Error::Authorization(AuthError::RoleInvalid(None)));
            }

            write_role_policy(&tx, &before, &after).await?;

            let persisted = read_role_policy(&tx, false).await?;
            if persisted.channels.len() != after.channels.len() {
                return Err(Error::message("channel policy/tree count mismatch"));
            }

            let next_audit = read_channel_audit_state(&tx, &persisted, change.channel_id).await?;
            let before_ch = audit_channel(&before, change.channel_id);
            let after_ch = audit_channel(&persisted, change.channel_id);
            let mut audit = AuditDetail::new(
                after.revision,
                audit_channel_scopes(&[before_ch.as_ref(), after_ch.as_ref()]),
            );
            audit.before = old_audit
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| Error::message(format!("encoding channel audit before: {e}")))?;
            audit.after = next_audit
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| Error::message(format!("encoding channel audit after: {e}")))?;

            if cleanup {
                append_role_cleanup_audit(&tx, &audit).await?;
            } else {
                append_role_audit(&tx, actor_id, change.kind.as_str(), &audit).await?;
            }

            Ok((persisted, change.channel_id))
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
            .map_err(|e| Error::database("committing role channel change", e))?;
        Ok(result)
    }
}

pub(crate) async fn validate_channel_override_members(
    tx: &Transaction<'_>,
    overrides: &[RoleOverride],
) -> Result<(), Error> {
    let mut seen: HashSet<i64> = HashSet::new();
    let mut ids: Vec<i64> = Vec::new();
    for ov in overrides {
        if ov.user_id > 0 && seen.insert(ov.user_id) {
            ids.push(ov.user_id);
        }
    }
    if ids.is_empty() {
        return Ok(());
    }
    let rows = tx
        .query(
            "SELECT id FROM users WHERE id = ANY($1) ORDER BY id FOR KEY SHARE",
            &[&ids],
        )
        .await
        .map_err(|e| Error::database("validating channel override members", e))?;
    if rows.len() != ids.len() {
        return Err(Error::Authorization(AuthError::RoleInvalid(None)));
    }
    Ok(())
}

async fn prune_temporary_role_policy(
    tx: &Transaction<'_>,
    before: &RolePolicy,
    change: &ChannelTreeChange,
) -> Result<RolePolicy, Error> {
    if change.expected_revision != before.revision {
        return Err(Error::Authorization(AuthError::RoleConflict));
    }
    let eligible: bool = tx
        .query_one(
            "SELECT EXISTS( \
                SELECT 1 FROM channels c \
                WHERE c.id = $1 AND c.channel_type = 0 \
                  AND NOT EXISTS(SELECT 1 FROM channels child WHERE child.parent_id = c.id) \
             )",
            &[&change.channel_id],
        )
        .await
        .map_err(|e| Error::database("checking temporary channel eligibility", e))?
        .get(0);
    if !eligible {
        return Err(Error::Authorization(AuthError::LifecycleUnchanged));
    }
    let mut next = before.clone();
    next.channels
        .retain(|ch| ch.channel_id != change.channel_id);
    next.revision = next.revision.wrapping_add(1);
    let eval = RoleEvaluator::new(next).map_err(|e| Error::Authorization(AuthError::from(e)))?;
    Ok(eval.policy().clone())
}

async fn append_role_cleanup_audit(tx: &Transaction<'_>, entry: &AuditDetail) -> Result<(), Error> {
    let detail = serde_json::to_string(entry)
        .map_err(|e| Error::message(format!("encoding cleanup audit detail: {e}")))?;
    tx.execute(
        "INSERT INTO audit_log(actor_unique_id, action, target, detail, scope_channel_ids) \
         VALUES('system:temporary-channel-cleanup', 'roles.channel_cleanup', 'authorization', $1, $2)",
        &[&detail, &entry.channels],
    )
    .await
    .map_err(|e| Error::database("appending temporary channel cleanup audit", e))?;
    Ok(())
}
