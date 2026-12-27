//! Compact role and channel audit projections (port of `internal/store/role_audit.go`).

use noxa_authorization::{ChannelPolicy, Role, RoleChange, RoleChangeKind, RoleMember, RolePolicy};
use serde::Serialize;
use serde_json::{Value, json};
use tokio_postgres::Transaction;

use crate::audit_detail::AuditDetail;
use crate::error::Error;
use crate::role_channels::RoleChannelSettings;
use crate::store::sha256_hex;

#[derive(Debug, Clone, Serialize)]
struct AuditedRole {
    #[serde(flatten)]
    role: Role,
    #[serde(skip_serializing_if = "String::is_empty")]
    icon_image_hash: String,
}

fn compact_audit_role(mut role: Role) -> AuditedRole {
    let image = role.icon_image.take().unwrap_or_default();
    let icon_image_hash = if image.is_empty() {
        String::new()
    } else {
        sha256_hex(image.as_bytes())
    };
    AuditedRole {
        role,
        icon_image_hash,
    }
}

fn audit_role_list(policy: &RolePolicy) -> Vec<AuditedRole> {
    policy
        .roles
        .iter()
        .cloned()
        .map(compact_audit_role)
        .collect()
}

fn audit_role(policy: &RolePolicy, id: i64) -> Option<AuditedRole> {
    policy
        .roles
        .iter()
        .find(|r| r.id == id)
        .cloned()
        .map(compact_audit_role)
}

fn audit_member(policy: &RolePolicy, id: i64) -> RoleMember {
    policy
        .members
        .iter()
        .find(|m| m.user_id == id)
        .cloned()
        .unwrap_or(RoleMember {
            user_id: id,
            role_ids: Vec::new(),
        })
}

pub(crate) fn audit_channel(policy: &RolePolicy, id: i64) -> Option<ChannelPolicy> {
    policy.channels.iter().find(|c| c.channel_id == id).cloned()
}

pub(crate) fn audit_channel_scopes(channels: &[Option<&ChannelPolicy>]) -> Vec<i64> {
    let mut ids: Vec<i64> = Vec::new();
    for ch in channels.iter().flatten() {
        ids.push(ch.channel_id);
        if ch.parent_id > 0 {
            ids.push(ch.parent_id);
        }
    }
    ids.sort_unstable();
    ids.dedup();
    ids
}

fn to_opt_value<T: Serialize>(v: Option<T>) -> Option<Value> {
    v.and_then(|val| serde_json::to_value(val).ok())
}

pub(crate) fn role_audit_detail(
    before: &RolePolicy,
    after: &RolePolicy,
    change: &RoleChange,
) -> AuditDetail {
    let mut detail = AuditDetail::new(after.revision, Vec::new());
    if change.kind == RoleChangeKind::ROLE_CREATE || change.kind == RoleChangeKind::ROLE_UPDATE {
        detail.before = to_opt_value(audit_role(before, change.role.id));
        detail.after = to_opt_value(audit_role(after, change.role.id));
    } else if change.kind == RoleChangeKind::ROLE_DELETE {
        detail.before = to_opt_value(audit_role(before, change.role_id));
        detail.after = to_opt_value(audit_role(after, change.role_id));
    } else if change.kind == RoleChangeKind::ROLES_REORDER {
        detail.before = serde_json::to_value(audit_role_list(before)).ok();
        detail.after = serde_json::to_value(audit_role_list(after)).ok();
    } else if change.kind == RoleChangeKind::MEMBER_ROLES_SET {
        detail.before = serde_json::to_value(audit_member(before, change.user_id)).ok();
        detail.after = serde_json::to_value(audit_member(after, change.user_id)).ok();
    } else if change.kind == RoleChangeKind::CHANNEL_ACCESS_SET {
        let old = audit_channel(before, change.channel.channel_id);
        let next = audit_channel(after, change.channel.channel_id);
        detail.channels = audit_channel_scopes(&[old.as_ref(), next.as_ref()]);
        detail.before = to_opt_value(old);
        detail.after = to_opt_value(next);
    } else if change.kind == RoleChangeKind::DEFAULT_MEMBER_ROLE_SET {
        detail.before = Some(json!({ "default_member_role_id": before.default_member_role_id }));
        detail.after = Some(json!({ "default_member_role_id": after.default_member_role_id }));
    } else if change.kind == RoleChangeKind::OWNER_TRANSFER {
        detail.before = Some(json!({ "owner_id": before.owner_id }));
        detail.after = Some(json!({ "owner_id": after.owner_id }));
    }
    detail
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ChannelAuditState {
    pub access: ChannelPolicy,
    pub settings: RoleChannelSettings,
    pub channel_type: i32,
}

/// Reads display/edit metadata for channel auditing. Passwords, hashes, and
/// encryption material are never selected into an audit object.
pub(crate) async fn read_channel_audit_state(
    tx: &Transaction<'_>,
    policy: &RolePolicy,
    id: i64,
) -> Result<Option<ChannelAuditState>, Error> {
    let Some(access) = audit_channel(policy, id) else {
        return Ok(None);
    };
    let row = tx
        .query_one(
            "SELECT name, COALESCE(topic, ''), COALESCE(description, ''), order_index, \
                    COALESCE(max_clients, 0), slow_mode_seconds, opus_bitrate, \
                    opus_fec, opus_dtx, opus_stereo, channel_type \
             FROM channels WHERE id = $1",
            &[&id],
        )
        .await
        .map_err(|e| Error::database("reading channel audit state", e))?;

    let order_index: i32 = row.get(3);
    let max_clients: i32 = row.get(4);
    let slow_mode_seconds: i32 = row.get(5);
    let opus_bitrate: i32 = row.get(6);
    let channel_type: i16 = row.get(10);

    Ok(Some(ChannelAuditState {
        access,
        settings: RoleChannelSettings {
            password_hash: None,
            name: row.get(0),
            topic: row.get(1),
            description: row.get(2),
            order_index,
            max_clients,
            slow_mode_seconds,
            opus_bitrate,
            opus_fec: row.get(7),
            opus_dtx: row.get(8),
            opus_stereo: row.get(9),
        },
        channel_type: i32::from(channel_type),
    }))
}
