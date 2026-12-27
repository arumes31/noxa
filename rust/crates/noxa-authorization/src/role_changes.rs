//! One atomic change of roles, memberships or channel access, checked against
//! the policy it starts from.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::capabilities::{Capability, channel_capabilities, wire_name};
use crate::error::Error;
use crate::go_json;
use crate::roles::{
    ChannelPolicy, OverrideEffect, Role, RoleEvaluator, RoleMember, RoleOverride, RolePolicy,
};

wire_name! {
    RoleChangeKind {
        ROLE_CREATE = "role_create",
        ROLE_UPDATE = "role_update",
        ROLE_DELETE = "role_delete",
        ROLES_REORDER = "roles_reorder",
        MEMBER_ROLES_SET = "member_roles_set",
        CHANNEL_ACCESS_SET = "channel_access_set",
        DEFAULT_MEMBER_ROLE_SET = "default_member_role_set",
        OWNER_TRANSFER = "owner_transfer",
    }
}

/// One atomic operation. The actor comes from the authenticated transport,
/// never from this request. The id of a created role is allocated by the
/// store; role order is lowest first and includes @everyone. Only the native
/// transport resolves `member_unique_id`, for the first `MEMBER_ROLES_SET` of
/// an online verified guest.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleChange {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub kind: RoleChangeKind,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub expected_revision: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub role: Role,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub role_id: i64,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub role_ids: Vec<i64>,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub user_id: i64,
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "String::is_empty"
    )]
    pub member_unique_id: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub channel: ChannelPolicy,
    /// Set by transports whose role message cannot carry the deletion
    /// protection: an update then keeps the stored flag.
    #[serde(skip)]
    pub keep_deletion_protection: bool,
}

/// Checks all authority against `p` and returns a separate validated
/// snapshot. Persistence must serialize read, check and write, and commit the
/// audit record together with the new revision.
pub fn apply_role_change(
    p: &RolePolicy,
    actor_id: i64,
    change: RoleChange,
) -> Result<RolePolicy, Error> {
    let mut change = change;
    // Live guest enrollment is resolved by the native server, never here.
    if !change.member_unique_id.is_empty() {
        return Err(Error::RoleInvalid(None));
    }
    let e = RoleEvaluator::new(p.clone()).map_err(Error::InvalidCurrentPolicy)?;
    if change.expected_revision != p.revision {
        return Err(Error::RoleConflict);
    }
    if actor_id < 1 {
        return Err(Error::RoleForbidden);
    }
    let owner = actor_id == p.owner_id;
    let mut next = p.clone();
    let kind = change.kind.clone();
    if kind != RoleChangeKind::CHANNEL_ACCESS_SET
        && !e.allows(actor_id, 0, &Capability::MANAGE_ROLES)
    {
        return Err(Error::RoleForbidden);
    }
    let forbidden = |allowed: bool| {
        if allowed {
            Ok(())
        } else {
            Err(Error::RoleForbidden)
        }
    };
    let valid = |valid: bool| {
        if valid {
            Ok(())
        } else {
            Err(Error::RoleInvalid(None))
        }
    };
    if kind == RoleChangeKind::ROLE_CREATE {
        let mut r = change.role;
        valid(r.id >= 1 && p.roles.len() < 250 && !e.roles.contains_key(&r.id))?;
        forbidden(owner || e.highest_role(actor_id) != 0)?;
        forbidden(can_grant_capabilities(&e, actor_id, 0, &r.permissions))?;
        // Insert below all assigned roles and keep their order.
        for role in next.roles.iter_mut().filter(|role| role.position > 0) {
            role.position = role.position.wrapping_add(1);
        }
        forbidden(!r.deletion_protected || owner)?;
        r.deletion_protected |= r.permissions.contains(&Capability::ADMINISTRATOR);
        r.position = 1;
        next.roles.push(r);
    } else if kind == RoleChangeKind::ROLE_UPDATE {
        let mut r = change.role;
        let old = e.roles.get(&r.id).filter(|old| old.position == r.position);
        let old = old.ok_or(Error::RoleInvalid(None))?;
        forbidden(e.can_manage_role(actor_id, old.id))?;
        if change.keep_deletion_protection {
            r.deletion_protected = old.deletion_protected;
        }
        forbidden(old.deletion_protected == r.deletion_protected || owner)?;
        let added = added_capabilities(&old.permissions, &r.permissions);
        forbidden(can_grant_capabilities(&e, actor_id, 0, &added))?;
        valid(old.id != p.everyone_id || r.name == "@everyone")?;
        if r.icon_image.is_none() {
            r.icon_image.clone_from(&old.icon_image);
        }
        for role in next.roles.iter_mut().filter(|role| role.id == old.id) {
            *role = r.clone();
        }
        if !owner && !added.is_empty() {
            let candidate = RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
            let changed = HashSet::from([old.id]);
            let everyone = old.id == p.everyone_id;
            // Members with the same roles gain the same; check each set once.
            let mut seen_sets = HashSet::new();
            let guest = everyone.then_some((0, &[][..]));
            let holders = p
                .members
                .iter()
                .filter(|m| everyone || m.role_ids.contains(&old.id));
            for (user_id, role_ids) in guest
                .into_iter()
                .chain(holders.map(|m| (m.user_id, &m.role_ids[..])))
            {
                let mut sorted = role_ids.to_vec();
                sorted.sort_unstable();
                if seen_sets.insert(sorted) {
                    authorize_member_channel_gains(&e, &candidate, actor_id, user_id, &changed)?;
                }
            }
        }
    } else if kind == RoleChangeKind::ROLE_DELETE {
        let id = change.role_id;
        forbidden(!e.roles.get(&id).is_some_and(|r| r.deletion_protected))?;
        valid(id != p.everyone_id)?;
        forbidden(e.can_manage_role(actor_id, id))?;
        next.roles.retain(|r| r.id != id);
        next.roles.sort_by_key(|r| r.position);
        for (position, role) in (0..).zip(&mut next.roles) {
            role.position = position;
        }
        for member in &mut next.members {
            member.role_ids.retain(|role_id| *role_id != id);
        }
        for channel in &mut next.channels {
            channel.overrides.retain(|o| o.role_id != id);
        }
        if next.default_member_role_id == id {
            next.default_member_role_id = 0;
        }
        // Deleting a role removes its denying overrides, which can give its
        // members channel capabilities, as removing it from each of them would.
        let denies = |o: &RoleOverride| o.role_id == id && o.effect == OverrideEffect::DENY;
        if !owner && p.channels.iter().any(|ch| ch.overrides.iter().any(denies)) {
            let candidate = RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
            let changed = HashSet::from([id]);
            for m in p.members.iter().filter(|m| m.role_ids.contains(&id)) {
                authorize_member_channel_gains(&e, &candidate, actor_id, m.user_id, &changed)?;
            }
        }
    } else if kind == RoleChangeKind::ROLES_REORDER {
        let ids = &change.role_ids;
        valid(ids.len() == p.roles.len() && ids.first() == Some(&p.everyone_id))?;
        let mut seen = HashSet::new();
        for (position, id) in (0..).zip(ids) {
            let r = e
                .roles
                .get(id)
                .filter(|_| seen.insert(id))
                .ok_or(Error::RoleInvalid(None))?;
            let may_move = e.can_manage_role(actor_id, *id) && position < e.highest_role(actor_id);
            forbidden(owner || r.position == position || may_move)?;
            for role in next.roles.iter_mut().filter(|role| role.id == *id) {
                role.position = position;
            }
        }
    } else if kind == RoleChangeKind::MEMBER_ROLES_SET {
        valid(change.user_id >= 1)?;
        forbidden(e.can_manage_member(actor_id, change.user_id))?;
        // Bound and deduplicate the request before any comparison, so the
        // work stays linear while the shared gate is held.
        valid(change.role_ids.len() <= p.roles.len())?;
        let mut requested = HashSet::new();
        valid(change.role_ids.iter().all(|id| requested.insert(*id)))?;
        let old = e.member_roles(change.user_id);
        let mut changed = HashSet::new();
        for id in old.iter().chain(&change.role_ids) {
            if old.contains(id) == requested.contains(id) {
                continue;
            }
            changed.insert(*id);
            forbidden(e.can_manage_role(actor_id, *id))?;
            let grants = requested.contains(id);
            forbidden(
                !grants || can_grant_capabilities(&e, actor_id, 0, &e.roles[id].permissions),
            )?;
        }
        next.members.retain(|m| m.user_id != change.user_id);
        if !change.role_ids.is_empty() {
            next.members.push(RoleMember {
                user_id: change.user_id,
                role_ids: change.role_ids,
            });
        }
        if !changed.is_empty() && !owner {
            let candidate = RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
            authorize_member_channel_gains(&e, &candidate, actor_id, change.user_id, &changed)?;
        }
    } else if kind == RoleChangeKind::OWNER_TRANSFER {
        forbidden(owner)?;
        valid(change.user_id >= 1 && change.user_id != p.owner_id)?;
        // Persistence verifies that the target is a registered account.
        next.owner_id = change.user_id;
    } else if kind == RoleChangeKind::DEFAULT_MEMBER_ROLE_SET {
        forbidden(owner)?;
        next.default_member_role_id = change.role_id;
    } else if kind == RoleChangeKind::CHANNEL_ACCESS_SET {
        let old = e
            .channels
            .get(&change.channel.channel_id)
            .ok_or(Error::RoleInvalid(None))?;
        if old.parent_id > 0 && !e.allows(actor_id, old.parent_id, &Capability::VIEW_CHANNEL) {
            // The management projection flattens a hidden parent. An access
            // edit keeps the real parent; it never moves a channel.
            valid(change.channel.parent_id == 0)?;
            change.channel.parent_id = old.parent_id;
        } else {
            valid(old.parent_id == change.channel.parent_id)?;
        }
        forbidden(e.allows(actor_id, old.channel_id, &Capability::MANAGE_CHANNEL_ACCESS))?;
        // Lifecycle markers belong to the stored channel, never to a draft.
        change.channel.system_kind.clone_from(&old.system_kind);
        for channel in next
            .channels
            .iter_mut()
            .filter(|ch| ch.channel_id == old.channel_id)
        {
            *channel = change.channel.clone();
        }
        // Resolve sync before authorizing: switching it can add or remove
        // inherited grants just as an edited override can.
        let candidate = RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
        authorize_changed_channel_access(&e, &candidate, actor_id)?;
    } else {
        return Err(Error::RoleInvalid(None));
    }
    next.revision = next.revision.wrapping_add(1); // Go's int64 wraps
    next.roles.sort_by_key(|r| r.position);
    RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
    Ok(next)
}

fn can_grant_capabilities(
    e: &RoleEvaluator,
    actor_id: i64,
    channel_id: i64,
    capabilities: &[Capability],
) -> bool {
    let owner = actor_id == e.policy.owner_id;
    capabilities
        .iter()
        .all(|c| (owner || *c != Capability::ADMINISTRATOR) && e.allows(actor_id, channel_id, c))
}

/// An edited parent also changes the channels synced to it. Every changed
/// effective policy is checked against what the actor could do before,
/// including a descendant the actor may not edit although the parent is fine.
pub(crate) fn authorize_changed_channel_access(
    before: &RoleEvaluator,
    after: &RoleEvaluator,
    actor_id: i64,
) -> Result<(), Error> {
    if actor_id == before.policy.owner_id {
        return Ok(());
    }
    let groups = before.role_set_groups();
    for &id in after.channels.keys() {
        let (old, new) = (
            before.effective_overrides(id),
            after.effective_overrides(id),
        );
        authorize_override_changes(before, actor_id, id, old, new)?;
        authorize_override_gains(before, after, actor_id, id, id, &groups, old, new)?;
    }
    Ok(())
}

impl RoleEvaluator {
    /// Groups the users whose capabilities are the same wherever no override
    /// names them: user 0 (guests and members without roles) and the members
    /// of each distinct list of roles. The owner holds everything already.
    pub(crate) fn role_set_groups(&self) -> Vec<Vec<i64>> {
        let mut groups = vec![vec![0]];
        let mut index: HashMap<&[i64], usize> = HashMap::new();
        for m in self
            .policy
            .members
            .iter()
            .filter(|m| m.user_id != self.policy.owner_id)
        {
            let i = *index.entry(&m.role_ids).or_insert_with(|| {
                groups.push(Vec::new());
                groups.len() - 1
            });
            groups[i].push(m.user_id);
        }
        groups
    }
}

/// Rejects an override change through which anyone gains a channel capability
/// the actor cannot use there. `authorize_override_changes` checks only the
/// capability each override names, but one override can make dependent grants
/// effective (an allowed `VIEW_CHANNEL` unlocks an existing `READ_HISTORY`).
/// A new channel is compared with its parent (`old_channel`). Every user an
/// override names is checked, and of each group one member that none names.
#[expect(clippy::too_many_arguments)]
pub(crate) fn authorize_override_gains(
    before: &RoleEvaluator,
    after: &RoleEvaluator,
    actor_id: i64,
    old_channel: i64,
    new_channel: i64,
    groups: &[Vec<i64>],
    old_overrides: &[RoleOverride],
    new_overrides: &[RoleOverride],
) -> Result<(), Error> {
    if actor_id == before.policy.owner_id || old_overrides == new_overrides {
        return Ok(());
    }
    let mut subjects: Vec<i64> = Vec::new();
    for o in old_overrides.iter().chain(new_overrides) {
        if o.user_id > 0 && !subjects.contains(&o.user_id) {
            subjects.push(o.user_id);
        }
    }
    let unnamed = |group: &Vec<i64>| group.iter().find(|id| !subjects.contains(id)).copied();
    let unnamed: Vec<i64> = groups.iter().filter_map(unnamed).collect();
    subjects.extend(unnamed);
    for capability in channel_capabilities() {
        if before.allows(actor_id, old_channel, capability) {
            continue;
        }
        let gains = |subject: &i64| {
            !before.allows(*subject, old_channel, capability)
                && after.allows(*subject, new_channel, capability)
        };
        if subjects.iter().any(gains) {
            return Err(Error::RoleForbidden);
        }
    }
    Ok(())
}

pub(crate) fn authorize_override_changes(
    before: &RoleEvaluator,
    actor_id: i64,
    channel_id: i64,
    old_overrides: &[RoleOverride],
    new_overrides: &[RoleOverride],
) -> Result<(), Error> {
    if actor_id == before.policy.owner_id || old_overrides == new_overrides {
        return Ok(());
    }
    let manages = before.allows(actor_id, channel_id, &Capability::MANAGE_CHANNEL_ACCESS);
    for o in old_overrides.iter().chain(new_overrides) {
        if old_overrides.contains(o) && new_overrides.contains(o) {
            continue;
        }
        if !manages
            || !before.allows(actor_id, channel_id, &o.capability)
            || (o.role_id != 0 && !before.can_manage_channel_role(actor_id, channel_id, o.role_id))
            || (o.user_id != 0 && !before.can_manage_member(actor_id, o.user_id))
        {
            return Err(Error::RoleForbidden);
        }
    }
    Ok(())
}

/// Rejects a change of role membership that gives the target a channel
/// capability the actor cannot use in that channel, through the overrides of
/// a changed role (an allowing one of an added role, a denying one of a
/// removed role) or through its grants. Every channel capability is compared
/// in each affected channel, because one override can make dependent grants
/// effective. Server-wide grants are checked separately.
fn authorize_member_channel_gains(
    before: &RoleEvaluator,
    after: &RoleEvaluator,
    actor_id: i64,
    target_id: i64,
    changed: &HashSet<i64>,
) -> Result<(), Error> {
    if actor_id == before.policy.owner_id {
        return Ok(());
    }
    // A role with channel permissions of its own grants access in channels
    // that have no override naming it.
    let grants = |role_id: &i64| {
        after.roles.get(role_id).is_some_and(|r| {
            let channel = |c: &Capability| {
                *c == Capability::ADMINISTRATOR || channel_capabilities().any(|k| k == c)
            };
            r.permissions.iter().any(channel)
        })
    };
    let held = |role_id: &&i64| {
        **role_id == before.policy.everyone_id || after.member_roles(target_id).contains(*role_id)
    };
    let all_channels = changed.iter().filter(held).any(grants);
    for &id in after.channels.keys() {
        // The overrides of a deleted role exist only before the change.
        let mut overrides = before
            .effective_overrides(id)
            .iter()
            .chain(after.effective_overrides(id));
        if !all_channels && !overrides.any(|o| changed.contains(&o.role_id)) {
            continue;
        }
        for capability in channel_capabilities() {
            let gained = !before.allows(target_id, id, capability)
                && after.allows(target_id, id, capability);
            if gained && !before.allows(actor_id, id, capability) {
                return Err(Error::RoleForbidden);
            }
        }
    }
    Ok(())
}

fn added_capabilities(before: &[Capability], after: &[Capability]) -> Vec<Capability> {
    after
        .iter()
        .filter(|c| !before.contains(c))
        .cloned()
        .collect()
}
