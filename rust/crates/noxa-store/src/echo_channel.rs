//! Echo loopback channel provisioning and default topic migration
//! (port of `internal/store/echo_channel.go`).

use noxa_authorization::{
    Capability, ChannelPolicy, Error as AuthError, OverrideEffect, RoleEvaluator, RoleOverride,
};
use serde_json::json;
use tokio_postgres::Transaction;

use crate::audit_detail::AuditDetail;
use crate::error::Error;
use crate::role_audit::read_channel_audit_state;
use crate::role_channels::RoleChannelCreate;
use crate::roles::{read_role_policy, write_role_policy};
use crate::store::Store;

const DEFAULT_ECHO_CHANNEL_TOPIC: &str =
    "Private microphone echo test. Only you hear your microphone. Wear headphones.";
const OLD_ECHO_CHANNEL_TOPIC: &str =
    "Shared microphone echo test. Wear headphones; others in this channel can hear you.";

const ECHO_CAPABILITIES: [Capability; 3] = [
    Capability::VIEW_CHANNEL,
    Capability::CONNECT,
    Capability::SPEAK,
];

impl Store {
    /// Provisions the configured loopback echo channel (or updates the legacy
    /// system-created default topic if already present) before serving starts.
    pub async fn ensure_echo_channel(&self, name: &str) -> Result<i64, Error> {
        let probe = RoleChannelCreate {
            name: name.to_owned(),
            channel_type: 2,
            ..RoleChannelCreate::default()
        };
        if !probe.valid() {
            return Err(Error::Authorization(AuthError::RoleInvalid(None)));
        }

        let mut client = self.get_client("ensuring echo channel").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning ensure echo channel", e))?;

        let body_res: Result<i64, Error> = async {
            let cfg_row = tx
                .query_opt(
                    "SELECT active FROM authorization_config WHERE singleton FOR UPDATE",
                    &[],
                )
                .await
                .map_err(|e| Error::database("locking authorization_config", e))?;
            let Some(cfg_row) = cfg_row else {
                return Err(Error::Authorization(AuthError::RolesNotConfigured));
            };
            let active: bool = cfg_row.get(0);
            if !active {
                return Err(Error::Authorization(AuthError::RolesInactive));
            }

            tx.batch_execute("LOCK TABLE channels IN SHARE ROW EXCLUSIVE MODE")
                .await
                .map_err(|e| Error::database("locking channels", e))?;

            let before = read_role_policy(&tx, false).await?;
            let eval = RoleEvaluator::new(before.clone())
                .map_err(|e| Error::Authorization(AuthError::from(e)))?;

            let count: i64 = tx
                .query_one("SELECT count(*) FROM channels", &[])
                .await
                .map_err(|e| Error::database("counting channels", e))?
                .get(0);
            if count != i64::try_from(before.channels.len()).unwrap_or(i64::MAX) {
                return Err(Error::Authorization(AuthError::Unavailable(None)));
            }

            if let Some(existing) = tx
                .query_opt(
                    "SELECT id FROM channels WHERE name = $1 ORDER BY id LIMIT 1",
                    &[&name],
                )
                .await
                .map_err(|e| Error::database("looking up echo channel", e))?
            {
                let id: i64 = existing.get(0);
                migrate_echo_channel_topic(&tx, before.revision, id).await?;
                return Ok(id);
            }

            let id: i64 = tx
                .query_one(
                    "INSERT INTO channels(name, topic, channel_type, opus_bitrate, opus_fec) \
                     VALUES($1, $2, 2, 32000, TRUE) RETURNING id",
                    &[&name, &DEFAULT_ECHO_CHANNEL_TOPIC],
                )
                .await
                .map_err(|e| Error::database("creating echo channel", e))?
                .get(0);

            let mut after = eval.policy().clone();
            let overrides = ECHO_CAPABILITIES
                .iter()
                .map(|cap| RoleOverride {
                    role_id: after.everyone_id,
                    user_id: 0,
                    capability: cap.clone(),
                    effect: OverrideEffect::ALLOW,
                })
                .collect();
            after.channels.push(ChannelPolicy {
                channel_id: id,
                parent_id: 0,
                synced: false,
                system_kind: String::new(),
                overrides,
            });
            after.revision = after.revision.wrapping_add(1);
            RoleEvaluator::new(after.clone())
                .map_err(|e| Error::Authorization(AuthError::from(e)))?;

            write_role_policy(&tx, &before, &after).await?;

            let next_audit = read_channel_audit_state(&tx, &after, id).await?;
            let mut detail_obj = AuditDetail::new(after.revision, vec![id]);
            detail_obj.after = next_audit
                .map(serde_json::to_value)
                .transpose()
                .map_err(|e| Error::message(format!("encoding echo channel audit: {e}")))?;
            let detail = serde_json::to_string(&detail_obj)
                .map_err(|e| Error::message(format!("encoding echo channel audit: {e}")))?;

            let scopes = [id];
            tx.execute(
                "INSERT INTO audit_log(actor_unique_id, action, target, detail, scope_channel_ids) \
                 VALUES('system:echo-channel', 'roles.echo_channel_create', 'authorization', $1, $2)",
                &[&detail, &&scopes[..]],
            )
            .await
            .map_err(|e| Error::database("auditing echo channel creation", e))?;

            Ok(id)
        }
        .await;

        let id = match body_res {
            Ok(id) => id,
            Err(err) => {
                let _ = tx.rollback().await;
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing echo channel", e))?;
        Ok(id)
    }
}

async fn migrate_echo_channel_topic(
    tx: &Transaction<'_>,
    revision: i64,
    id: i64,
) -> Result<(), Error> {
    let changed = tx
        .execute(
            "UPDATE channels SET topic = $1 \
             WHERE id = $2 AND topic = $3 AND created_by IS NULL \
               AND EXISTS (SELECT 1 FROM audit_log \
                   WHERE actor_unique_id = 'system:echo-channel' \
                     AND action = 'roles.echo_channel_create' \
                     AND $2 = ANY(scope_channel_ids))",
            &[&DEFAULT_ECHO_CHANNEL_TOPIC, &id, &OLD_ECHO_CHANNEL_TOPIC],
        )
        .await
        .map_err(|e| Error::database("migrating echo channel topic", e))?;
    if changed == 0 {
        return Ok(());
    }
    let mut detail_obj = AuditDetail::new(revision, vec![id]);
    detail_obj.before = Some(json!({ "topic": OLD_ECHO_CHANNEL_TOPIC }));
    detail_obj.after = Some(json!({ "topic": DEFAULT_ECHO_CHANNEL_TOPIC }));
    let detail = serde_json::to_string(&detail_obj)
        .map_err(|e| Error::message(format!("encoding echo topic audit: {e}")))?;
    let scopes = [id];
    tx.execute(
        "INSERT INTO audit_log(actor_unique_id, action, target, detail, scope_channel_ids) \
         VALUES('system:echo-channel', 'roles.echo_channel_topic_update', 'authorization', $1, $2)",
        &[&detail, &&scopes[..]],
    )
    .await
    .map_err(|e| Error::database("auditing echo topic update", e))?;
    Ok(())
}
