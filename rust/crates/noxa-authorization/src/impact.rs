//! What a change of channel access would do, without saving it.

use serde::{Deserialize, Serialize};

use crate::capabilities::{Capability, channel_capabilities};
use crate::channel_changes::{ChannelChangeKind, ChannelTreeChange, apply_channel_tree_change};
use crate::error::{Context, Error};
use crate::go_json;
use crate::role_changes::{RoleChange, RoleChangeKind, apply_role_change};
use crate::roles::{RoleEvaluator, RolePolicy};

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccessImpactChange {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub capability: Capability,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub before: bool,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub after: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemberAccessImpact {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub user_id: i64,
    /// The capabilities that change.
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub changes: Vec<AccessImpactChange>,
    /// Every channel capability, changed or not.
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub permissions: Vec<AccessImpactChange>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleAccessImpact {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub role_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub name: String,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub changes: Vec<AccessImpactChange>,
}

/// One channel and the given subjects at the committed base revision. It is
/// neither a committed change nor a count over the server.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelAccessImpact {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub revision: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub channel_id: i64,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub members: Vec<MemberAccessImpact>,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub roles: Vec<RoleAccessImpact>,
}

/// Applies the authorization and validation of saving to a private candidate,
/// without persistence or effects. The subjects are a page of the roster and
/// the anonymous guest. It compares the edited channel (`scope_id` zero) or
/// a managed descendant synced to it, and authorizes the whole draft.
pub fn preview_channel_access_in_scope(
    ctx: &dyn Context,
    p: &RolePolicy,
    actor_id: i64,
    change: RoleChange,
    scope_id: i64,
    user_ids: &[i64],
) -> Result<ChannelAccessImpact, Error> {
    ctx.check()?;
    let channel_id = change.channel.channel_id;
    if change.kind != RoleChangeKind::CHANNEL_ACCESS_SET
        || channel_id < 1
        || !valid_impact_subjects(user_ids)
    {
        return Err(Error::RoleInvalid(None));
    }
    let before = RoleEvaluator::new(p.clone())?;
    if actor_id < 1 || !before.allows(actor_id, channel_id, &Capability::MANAGE_CHANNEL_ACCESS) {
        return Err(Error::RoleForbidden);
    }
    let scope_id = before.impact_scope(actor_id, channel_id, scope_id)?;
    let after = RoleEvaluator::new(apply_role_change(p, actor_id, change)?)?;
    compare_channel_access(ctx, &before, &after, scope_id, user_ids)
}

/// Checks a creation or a move without allocating a stored channel id. A
/// creation reports channel 0 and "denied before" for every grant: there was
/// no channel. Settings, passwords and limits are not previewed. For a move
/// `preview_scope_id` may name a descendant synced to the moved channel; a
/// new channel has none and needs zero.
pub fn preview_channel_tree_in_scope(
    ctx: &dyn Context,
    p: &RolePolicy,
    actor_id: i64,
    change: ChannelTreeChange,
    preview_scope_id: i64,
    user_ids: &[i64],
) -> Result<ChannelAccessImpact, Error> {
    ctx.check()?;
    let mut change = change;
    let create = change.kind == ChannelChangeKind::CREATE;
    let access = &change.access;
    let valid = if create {
        change.channel_id == 0
            && access.channel_id == 0
            && !change.sync_to_parent
            && change.order_index.is_none()
            && preview_scope_id == 0
    } else {
        change.kind == ChannelChangeKind::MOVE
            && !change.temporary
            && access.channel_id == 0
            && access.parent_id == 0
            && !access.synced
            && access.overrides.is_empty()
    };
    if !valid || !valid_impact_subjects(user_ids) {
        return Err(Error::RoleInvalid(None));
    }
    let scope_id = if create {
        change.parent_id
    } else {
        change.channel_id
    };
    let before = RoleEvaluator::new(p.clone())?;
    if actor_id < 1 || !before.allows(actor_id, scope_id, &Capability::MANAGE_CHANNEL_ACCESS) {
        return Err(Error::RoleForbidden);
    }
    let compared = if create {
        // An id no channel has, also when the stored ids reach the largest.
        let unused = (1..).find(|id| !before.channels.contains_key(id));
        change.channel_id = unused.unwrap_or(i64::MAX);
        change.access.channel_id = change.channel_id;
        change.channel_id
    } else {
        before.impact_scope(actor_id, change.channel_id, preview_scope_id)?
    };
    let after = RoleEvaluator::new(apply_channel_tree_change(p, actor_id, &change)?)?;
    let mut result = compare_channel_access(ctx, &before, &after, compared, user_ids)?;
    if create {
        result.channel_id = 0;
    }
    Ok(result)
}

/// One to 101 different users, none negative.
fn valid_impact_subjects(user_ids: &[i64]) -> bool {
    let mut seen = std::collections::HashSet::new();
    (1..=101).contains(&user_ids.len()) && user_ids.iter().all(|id| *id >= 0 && seen.insert(id))
}

fn compare_channel_access(
    ctx: &dyn Context,
    before: &RoleEvaluator,
    after: &RoleEvaluator,
    channel_id: i64,
    user_ids: &[i64],
) -> Result<ChannelAccessImpact, Error> {
    let revision = before.policy.revision;
    let mut result = ChannelAccessImpact {
        revision,
        channel_id,
        members: Vec::new(),
        roles: Vec::new(),
    };
    // Each role is compared as the guest holding it besides @everyone, so no
    // account brings in the owner's rights or an override for a member.
    for role in &before.policy.roles {
        ctx.check()?;
        let mut changes = Vec::new();
        for capability in channel_capabilities() {
            let old = before
                .evaluate_as(0, &[role.id], channel_id, capability)
                .allowed;
            let new = after
                .evaluate_as(0, &[role.id], channel_id, capability)
                .allowed;
            if old != new {
                changes.push(AccessImpactChange {
                    capability: capability.clone(),
                    before: old,
                    after: new,
                });
            }
        }
        result.roles.push(RoleAccessImpact {
            role_id: role.id,
            name: role.name.clone(),
            changes,
        });
    }
    for &user_id in user_ids {
        ctx.check()?;
        let permissions: Vec<AccessImpactChange> = channel_capabilities()
            .map(|capability| AccessImpactChange {
                capability: capability.clone(),
                before: before.allows(user_id, channel_id, capability),
                after: after.allows(user_id, channel_id, capability),
            })
            .collect();
        let changes = permissions
            .iter()
            .filter(|p| p.before != p.after)
            .cloned()
            .collect();
        result.members.push(MemberAccessImpact {
            user_id,
            changes,
            permissions,
        });
    }
    Ok(result)
}

impl RoleEvaluator {
    /// The managed descendants whose whole path inherits from `source_id`.
    /// A custom branch is independent and left out, also when a child of it
    /// is synced. No policy and no name is exposed.
    pub fn impact_descendants(
        &self,
        ctx: &dyn Context,
        actor_id: i64,
        source_id: i64,
    ) -> Result<Vec<i64>, Error> {
        let manages = |id: i64| self.allows(actor_id, id, &Capability::MANAGE_CHANNEL_ACCESS);
        if actor_id < 1 || source_id < 1 || !manages(source_id) {
            return Err(Error::RoleForbidden);
        }
        let mut ids = Vec::new();
        for &id in self.channels.keys() {
            ctx.check()?;
            if id != source_id && self.synced_from(id, source_id) && manages(id) {
                ids.push(id);
            }
        }
        ids.sort_unstable();
        Ok(ids)
    }

    fn synced_from(&self, mut channel_id: i64, source_id: i64) -> bool {
        while channel_id != source_id {
            match self.channels.get(&channel_id) {
                Some(ch) if ch.synced && ch.parent_id != 0 => channel_id = ch.parent_id,
                _ => return false,
            }
        }
        true
    }

    fn impact_scope(&self, actor_id: i64, source_id: i64, scope_id: i64) -> Result<i64, Error> {
        if scope_id < 0 {
            return Err(Error::RoleInvalid(None));
        }
        let scope_id = if scope_id == 0 { source_id } else { scope_id };
        if !self.synced_from(scope_id, source_id)
            || !self.allows(actor_id, scope_id, &Capability::MANAGE_CHANNEL_ACCESS)
        {
            return Err(Error::RoleForbidden);
        }
        Ok(scope_id)
    }
}
