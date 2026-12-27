//! Home (`Lobby`) and dynamic `Public<N>` channel pool reconciliation
//! (port of `internal/store/home_channels.go`).

use std::collections::HashSet;

use noxa_authorization::{
    Capability, ChannelPolicy, Error as AuthError, OverrideEffect, RoleEvaluator, RoleOverride,
    RolePolicy,
};
use serde_json::json;

use crate::error::Error;
use crate::roles::{read_role_policy, write_role_policy};
use crate::store::Store;

struct HomeRoom {
    id: i64,
    parent: i64,
    name: String,
    kind: String,
}

const PUBLIC_CAPABILITIES: [Capability; 7] = [
    Capability::VIEW_CHANNEL,
    Capability::CONNECT,
    Capability::SPEAK,
    Capability::SHARE_CAMERA,
    Capability::SHARE_SCREEN,
    Capability::READ_HISTORY,
    Capability::SEND_MESSAGES,
];

impl Store {
    /// Provisions or adopts the `Lobby` home channel and ensures two empty
    /// `Public<N>` rooms exist before serving starts.
    pub async fn ensure_home_channels(&self) -> Result<RolePolicy, Error> {
        let empty = HashSet::new();
        match self.reconcile_home_channels(0, &empty, true).await {
            Ok(p) => Ok(p),
            Err(err) if matches!(err.as_authorization(), Some(AuthError::LifecycleUnchanged)) => {
                self.role_policy().await
            }
            Err(err) => Err(err),
        }
    }

    /// Reconciles the empty `Public<N>` pool against `occupied` channel IDs at
    /// `revision`.
    pub async fn reconcile_public_channels(
        &self,
        revision: i64,
        occupied: &HashSet<i64>,
    ) -> Result<RolePolicy, Error> {
        self.reconcile_home_channels(revision, occupied, false)
            .await
    }

    async fn reconcile_home_channels(
        &self,
        revision: i64,
        occupied: &HashSet<i64>,
        startup: bool,
    ) -> Result<RolePolicy, Error> {
        let mut client = self.get_client("reconciling home channels").await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| Error::database("beginning home channel reconciliation", e))?;

        let body_res: Result<RolePolicy, Error> = async {
            let cfg_row = tx
                .query_opt(
                    "SELECT active, revision FROM authorization_config WHERE singleton FOR UPDATE",
                    &[],
                )
                .await
                .map_err(|e| Error::database("locking authorization_config", e))?;
            let Some(cfg_row) = cfg_row else {
                return Err(Error::Authorization(AuthError::RolesNotConfigured));
            };
            let active: bool = cfg_row.get(0);
            let current: i64 = cfg_row.get(1);
            if !active {
                return Err(Error::Authorization(AuthError::RolesInactive));
            }
            if !startup && revision != current {
                return Err(Error::Authorization(AuthError::RoleConflict));
            }

            tx.batch_execute("LOCK TABLE channels IN SHARE ROW EXCLUSIVE MODE")
                .await
                .map_err(|e| Error::database("locking channels", e))?;

            let before = read_role_policy(&tx, false).await?;
            let eval = RoleEvaluator::new(before.clone())
                .map_err(|e| Error::Authorization(AuthError::from(e)))?;
            let mut after = eval.policy().clone();

            let rows = tx
                .query(
                    "SELECT id, COALESCE(parent_id, 0), name, system_kind \
                     FROM channels ORDER BY id",
                    &[],
                )
                .await
                .map_err(|e| Error::database("reading channels for home reconciliation", e))?;

            let mut rooms: Vec<HomeRoom> = rows
                .into_iter()
                .map(|r| HomeRoom {
                    id: r.get(0),
                    parent: r.get(1),
                    name: r.get(2),
                    kind: r.get(3),
                })
                .collect();

            if rooms.len() != before.channels.len() {
                return Err(Error::Authorization(AuthError::Unavailable(None)));
            }

            let mut home: i64 = 0;
            for r in &rooms {
                if r.kind == "home" {
                    home = r.id;
                }
            }

            let mut changed = false;
            let mut affected: Vec<i64> = Vec::new();

            if home == 0 && startup {
                for r in &rooms {
                    if r.parent == 0 && r.name == "Lobby" {
                        home = r.id;
                        break;
                    }
                }
                if home == 0 {
                    home = tx
                        .query_one(
                            "INSERT INTO channels(name, channel_type, system_kind, is_default) \
                             VALUES('Lobby', 2, 'home', TRUE) RETURNING id",
                            &[],
                        )
                        .await
                        .map_err(|e| Error::database("creating Lobby home channel", e))?
                        .get(0);
                    after.channels.push(ChannelPolicy {
                        channel_id: home,
                        system_kind: "home".to_owned(),
                        ..ChannelPolicy::default()
                    });
                } else {
                    tx.execute(
                        "UPDATE channels \
                         SET system_kind = 'home', channel_type = 2, text_only = FALSE, \
                             parent_id = NULL, password_hash = NULL, is_default = TRUE \
                         WHERE id = $1",
                        &[&home],
                    )
                    .await
                    .map_err(|e| Error::database("adopting Lobby home channel", e))?;
                    for ch in &mut after.channels {
                        if ch.channel_id == home {
                            ch.system_kind = "home".to_owned();
                        }
                    }
                }
                affected.push(home);
                changed = true;
            }

            if home == 0 {
                return Err(Error::Authorization(AuthError::Unavailable(None)));
            }

            if startup {
                for r in &mut rooms {
                    let Some(suffix) = r.name.strip_prefix("Public") else {
                        continue;
                    };
                    let Ok(n) = suffix.parse::<i32>() else {
                        continue;
                    };
                    if r.parent != home
                        || !r.kind.is_empty()
                        || n < 1
                        || r.name != format!("Public{n}")
                    {
                        continue;
                    }
                    let count = tx
                        .execute(
                            "UPDATE channels SET system_kind = 'public', channel_type = 2 \
                             WHERE id = $1 AND NOT text_only AND COALESCE(password_hash, '') = '' \
                               AND NOT EXISTS(SELECT 1 FROM channels child WHERE child.parent_id = $1)",
                            &[&r.id],
                        )
                        .await
                        .map_err(|e| Error::database("adopting Public room", e))?;
                    if count == 0 {
                        continue;
                    }
                    r.kind = "public".to_owned();
                    changed = true;
                    affected.push(r.id);
                    for ch in &mut after.channels {
                        if ch.channel_id == r.id {
                            ch.system_kind = "public".to_owned();
                        }
                    }
                }
            }

            let mut names: HashSet<String> = HashSet::new();
            let mut empty: Vec<(i64, String)> = Vec::new();
            for r in &rooms {
                if r.parent == home {
                    names.insert(r.name.clone());
                }
                if r.kind == "public" && r.parent == home && !occupied.contains(&r.id) {
                    empty.push((r.id, r.name.clone()));
                }
            }

            empty.sort_by(|a, b| {
                let na = a
                    .1
                    .strip_prefix("Public")
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                let nb = b
                    .1
                    .strip_prefix("Public")
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                na.cmp(&nb).then_with(|| a.0.cmp(&b.0))
            });

            while empty.len() > 2 {
                let (room_id, room_name) = empty.pop().expect("len > 2");
                let removed = tx
                    .execute(
                        "DELETE FROM channels \
                         WHERE id = $1 AND system_kind = 'public' \
                           AND NOT EXISTS(SELECT 1 FROM channels child WHERE child.parent_id = $1)",
                        &[&room_id],
                    )
                    .await
                    .map_err(|e| Error::database("pruning excess Public room", e))?;
                if removed != 1 {
                    return Err(Error::Authorization(AuthError::Unavailable(None)));
                }
                after.channels.retain(|ch| ch.channel_id != room_id);
                names.remove(&room_name);
                affected.push(room_id);
                changed = true;
            }

            while empty.len() < 2 {
                let mut number: i32 = 1;
                while names.contains(&format!("Public{number}")) {
                    number += 1;
                }
                let name = format!("Public{number}");
                let id: i64 = tx
                    .query_one(
                        "INSERT INTO channels(parent_id, name, channel_type, system_kind, order_index, opus_bitrate, opus_fec) \
                         VALUES($1, $2, 2, 'public', $3, 32000, TRUE) RETURNING id",
                        &[&home, &name, &number],
                    )
                    .await
                    .map_err(|e| Error::database("creating Public room", e))?
                    .get(0);

                let overrides = PUBLIC_CAPABILITIES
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
                    parent_id: home,
                    synced: false,
                    system_kind: "public".to_owned(),
                    overrides,
                });
                empty.push((id, name.clone()));
                names.insert(name);
                affected.push(id);
                changed = true;
            }

            if !changed {
                return Err(Error::Authorization(AuthError::LifecycleUnchanged));
            }

            after.revision = after.revision.wrapping_add(1);
            RoleEvaluator::new(after.clone())
                .map_err(|e| Error::Authorization(AuthError::from(e)))?;

            write_role_policy(&tx, &before, &after).await?;

            let persisted = read_role_policy(&tx, false).await?;
            if persisted.channels.len() != after.channels.len() {
                return Err(Error::Authorization(AuthError::Unavailable(None)));
            }

            let detail = json!({
                "revision": after.revision,
                "channels": affected,
            })
            .to_string();
            tx.execute(
                "INSERT INTO audit_log(actor_unique_id, action, target, detail, scope_channel_ids) \
                 VALUES('system:home-channels', 'roles.public_pool_reconcile', 'authorization', $1, $2)",
                &[&detail, &affected],
            )
            .await
            .map_err(|e| Error::database("auditing home channel reconciliation", e))?;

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
            .map_err(|e| Error::database("committing home channel reconciliation", e))?;
        Ok(persisted)
    }
}
