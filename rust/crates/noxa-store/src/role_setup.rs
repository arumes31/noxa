//! Read-only `roles-v1` setup inspection (port of `internal/store/role_setup.go`).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tokio_postgres::{IsolationLevel, Transaction};

use crate::error::Error;
use crate::migration_sql::quote_identifier;
use crate::roles::read_role_policy;
use crate::store::Store;

/// Operator-facing identity projection without credentials.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSetupIdentity {
    pub user_id: i64,
    pub unique_id: String,
    pub nickname: String,
}

/// Selected owner projection reporting credential presence only (never secrets).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSetupOwner {
    #[serde(flatten)]
    pub identity: RoleSetupIdentity,
    pub password_configured: bool,
    pub identity_key_configured: bool,
}

/// Snapshot report produced by [`Store::inspect_role_setup`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleSetupReport {
    pub state: String,
    pub configured: bool,
    pub model: String,
    pub active: bool,
    pub revision: i64,
    pub configured_owner_id: i64,
    #[serde(rename = "selected_owner")]
    pub owner: RoleSetupOwner,
    pub counts: BTreeMap<String, i64>,
    pub uncovered_channels: i64,
    pub issues: Vec<String>,
}

const INSPECTION_TABLES: [&str; 8] = [
    "users",
    "channels",
    "auth_roles",
    "auth_role_grants",
    "auth_member_roles",
    "auth_channel_access",
    "auth_channel_role_overrides",
    "auth_channel_member_overrides",
];

impl Store {
    /// Inspects `roles-v1` setup prerequisites inside a `REPEATABLE READ`
    /// read-only transaction without migrating, preparing, or activating.
    /// Owner selection matches exact `unique_id` only.
    pub async fn inspect_role_setup(&self, owner_uid: &str) -> Result<RoleSetupReport, Error> {
        if owner_uid.trim().is_empty() {
            return Err(Error::RoleSetupOwnerNotFound);
        }
        let mut client = self.get_client("inspecting role setup").await?;
        let tx = client
            .build_transaction()
            .isolation_level(IsolationLevel::RepeatableRead)
            .read_only(true)
            .start()
            .await
            .map_err(|e| Error::database("beginning role setup inspection", e))?;

        let report = match inspect_role_setup_tx(&tx, owner_uid).await {
            Ok(r) => r,
            Err(err) => {
                let _ = tx.rollback().await;
                if matches!(err.sql_state(), Some("42P01" | "42703")) {
                    return Err(Error::Joined(vec![Error::RoleSetupSchemaUnavailable, err]));
                }
                return Err(err);
            }
        };
        tx.commit()
            .await
            .map_err(|e| Error::database("committing role setup inspection", e))?;
        Ok(report)
    }
}

async fn inspect_role_setup_tx(
    tx: &Transaction<'_>,
    owner_uid: &str,
) -> Result<RoleSetupReport, Error> {
    let mut report = RoleSetupReport {
        state: "unprepared".to_owned(),
        counts: BTreeMap::new(),
        issues: Vec::new(),
        ..RoleSetupReport::default()
    };

    let owner_row = tx
        .query_opt(
            "SELECT id, unique_id, COALESCE(nickname, ''), \
                    COALESCE(password_hash, '') <> '', COALESCE(public_key, '') <> '' \
             FROM users WHERE unique_id = $1",
            &[&owner_uid],
        )
        .await
        .map_err(|e| Error::database("selecting owner for role setup", e))?;
    let Some(owner_row) = owner_row else {
        return Err(Error::RoleSetupOwnerNotFound);
    };
    report.owner = RoleSetupOwner {
        identity: RoleSetupIdentity {
            user_id: owner_row.get(0),
            unique_id: owner_row.get(1),
            nickname: owner_row.get(2),
        },
        password_configured: owner_row.get(3),
        identity_key_configured: owner_row.get(4),
    };

    let cfg_row = tx
        .query_opt(
            "SELECT model, active, revision, owner_id FROM authorization_config WHERE singleton",
            &[],
        )
        .await
        .map_err(|e| Error::database("reading authorization_config for setup", e))?;
    if let Some(row) = cfg_row {
        report.configured = true;
        report.model = row.get(0);
        report.active = row.get(1);
        report.revision = row.get(2);
        report.configured_owner_id = row.get(3);
    }

    for table in INSPECTION_TABLES {
        let query = format!("SELECT count(*) FROM {}", quote_identifier(table));
        let count: i64 = tx
            .query_one(&query, &[])
            .await
            .map_err(|e| Error::database(format!("counting {table}"), e))?
            .get(0);
        report.counts.insert(table.to_owned(), count);
    }

    report.uncovered_channels = tx
        .query_one(
            "SELECT count(*) FROM channels c \
             WHERE NOT EXISTS (SELECT 1 FROM auth_channel_access a WHERE a.channel_id = c.id)",
            &[],
        )
        .await
        .map_err(|e| Error::database("counting uncovered channels", e))?
        .get(0);

    if !report.configured {
        if report.counts.get("auth_roles").copied().unwrap_or(0) != 0
            || report
                .counts
                .get("auth_channel_access")
                .copied()
                .unwrap_or(0)
                != 0
        {
            report.state = "inconsistent".to_owned();
            report.issues.push("orphan_staging".to_owned());
        }
        return Ok(report);
    }

    report.state = if report.active {
        "active".to_owned()
    } else {
        "prepared_inactive".to_owned()
    };

    if report.uncovered_channels != 0 {
        report.state = "inconsistent".to_owned();
        report.issues.push("channels_without_policy".to_owned());
    }

    match read_role_policy(tx, false).await {
        Ok(_) => {}
        Err(err) if err.is_stored_role_policy_invalid() => {
            report.state = "inconsistent".to_owned();
            report.issues.push("invalid_role_policy".to_owned());
        }
        Err(err) => return Err(err),
    }

    Ok(report)
}
