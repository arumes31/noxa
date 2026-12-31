//! A change of the channel tree as far as the policy sees it.

use std::collections::HashSet;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::capabilities::{Capability, wire_name};
use crate::error::Error;
use crate::go_json;
use crate::role_changes::{
    authorize_changed_channel_access, authorize_override_changes, authorize_override_gains,
};
use crate::roles::{ChannelPolicy, RoleEvaluator, RolePolicy};

wire_name! {
    ChannelChangeKind {
        CREATE = "channel_create",
        MOVE = "channel_move",
        DELETE = "channel_delete",
        EDIT = "channel_edit",
    }
}

/// Only a transition of the policy and the tree. A channel lifecycle
/// transaction commits the resource row, the policy, the audit record and
/// the revision together; passwords and other settings are never part of it.
/// A created channel has an id allocated by the store and an explicit first
/// access policy. A move keeps the effective access unless `sync_to_parent`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelTreeChange {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub kind: ChannelChangeKind,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub expected_revision: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub channel_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub parent_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub temporary: bool,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub access: ChannelPolicy,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub sync_to_parent: bool,
    /// Changes the placement in the same move transaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_index: Option<i32>,
}

/// The deepest chain of parents the channel manager walks.
const MAX_DEPTH: usize = 64;

/// Authorizes against `p` and returns an independent snapshot. It changes no
/// resource, activates no policy and authorizes no automatic cleanup.
pub fn apply_channel_tree_change(
    p: &RolePolicy,
    actor_id: i64,
    change: &ChannelTreeChange,
) -> Result<RolePolicy, Error> {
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
    valid(change.order_index.is_none() || change.kind == ChannelChangeKind::MOVE)?;
    let e = RoleEvaluator::new(p.clone()).map_err(Error::InvalidCurrentPolicy)?;
    if change.expected_revision != p.revision {
        return Err(Error::RoleConflict);
    }
    forbidden(actor_id >= 1)?;
    valid(change.channel_id > 0 && change.parent_id >= 0)?;
    let (id, parent) = (change.channel_id, change.parent_id);
    let existing = e.channels.get(&id);
    forbidden(!existing.is_some_and(|ch| !ch.system_kind.is_empty()))?;
    forbidden(
        !e.channels
            .get(&parent)
            .is_some_and(|ch| ch.system_kind == "public"),
    )?;
    let manages = |channel_id: i64| e.allows(actor_id, channel_id, &Capability::MANAGE_CHANNELS);
    let manages_access =
        |channel_id: i64| e.allows(actor_id, channel_id, &Capability::MANAGE_CHANNEL_ACCESS);
    let mut next = p.clone();
    if change.kind == ChannelChangeKind::EDIT {
        forbidden(manages(id))?;
    } else if change.kind == ChannelChangeKind::CREATE {
        let access = &change.access;
        valid(access.system_kind.is_empty() && existing.is_none())?;
        valid(access.channel_id == id && access.parent_id == parent)?;
        let temporary =
            change.temporary && e.allows(actor_id, parent, &Capability::CREATE_TEMPORARY_CHANNELS);
        forbidden(manages(parent) || temporary)?;
        next.channels.push(access.clone());
        let candidate = RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
        // A custom child can get around the restrictions of its parent even
        // with an empty list, so it counts as a change of access.
        if !access.synced {
            forbidden(manages_access(parent))?;
            let (inherited, custom) = (
                e.effective_overrides(parent),
                candidate.effective_overrides(id),
            );
            authorize_override_changes(&e, actor_id, parent, inherited, custom)?;
            let groups = e.role_set_groups();
            authorize_override_gains(
                &e, &candidate, actor_id, parent, id, &groups, inherited, custom,
            )?;
        }
    } else if change.kind == ChannelChangeKind::MOVE {
        valid(existing.is_some())?;
        forbidden(manages(id) && manages(parent))?;
        forbidden(e.channel_subtree(id).into_iter().all(manages))?;
        forbidden(!change.sync_to_parent || manages_access(id))?;
        for channel in next.channels.iter_mut().filter(|ch| ch.channel_id == id) {
            channel.parent_id = parent;
            channel.synced = change.sync_to_parent;
            channel.overrides = match change.sync_to_parent {
                true => Vec::new(),
                false => e.effective_overrides(id).to_vec(),
            };
        }
        let candidate = RoleEvaluator::new(next.clone()).map_err(Error::invalid)?;
        authorize_changed_channel_access(&e, &candidate, actor_id)?;
    } else if change.kind == ChannelChangeKind::DELETE {
        valid(existing.is_some())?;
        let removed: HashSet<i64> = e.channel_subtree(id).into_iter().collect();
        forbidden(e.channel_subtree(id).into_iter().all(manages))?;
        next.channels.retain(|ch| !removed.contains(&ch.channel_id));
    } else {
        return Err(Error::RoleInvalid(None));
    }
    next.revision = next.revision.wrapping_add(1); // Go's int64 wraps
    let validated = RoleEvaluator::new(next).map_err(Error::invalid)?;
    for channel in validated.channels.values() {
        let chain =
            std::iter::successors(Some(channel), |ch| validated.channels.get(&ch.parent_id));
        valid(chain.take(MAX_DEPTH + 1).count() <= MAX_DEPTH)?;
    }
    Ok(Arc::unwrap_or_clone(validated.policy))
}

impl RoleEvaluator {
    /// A channel and everything below it, in the order of the policy.
    fn channel_subtree(&self, root: i64) -> Vec<i64> {
        let below = |channel: &&ChannelPolicy| {
            let chain =
                std::iter::successors(Some(*channel), |ch| self.channels.get(&ch.parent_id));
            chain.into_iter().any(|ch| ch.channel_id == root)
        };
        self.policy
            .channels
            .iter()
            .filter(below)
            .map(|ch| ch.channel_id)
            .collect()
    }
}
