//! What other parts read from a snapshot: cosmetics, the bounded management
//! projection, revoked read scopes, and the member roster types.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::capabilities::Capability;
use crate::error::{Context, Error};
use crate::go_json;
use crate::roles::{Role, RoleEvaluator, RolePolicy};

/// Public cosmetics only, never grants or overrides.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleAppearance {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub name: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub position: i64,
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "String::is_empty"
    )]
    pub color: String,
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "String::is_empty"
    )]
    pub icon: String,
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "go_json::is_false"
    )]
    pub hoist: bool,
}

/// Searches registered identities for the authorized management scope. Pages
/// go by the immutable user id; role assignments share the revision. An exact
/// native lookup may also return one online key-verified guest with user id
/// zero, who can be enrolled through `MEMBER_ROLES_SET`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemberQuery {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub channel_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub expected_revision: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub search: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub after_id: i64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemberIdentity {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub user_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub unique_id: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub nickname: String,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub role_ids: Vec<i64>,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub manageable: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MemberPage {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub revision: i64,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub entries: Vec<MemberIdentity>,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub more: bool,
}

/// Independent, editable role templates, lowest first. Setup assigns the ids
/// and never assigns members.
pub fn starter_roles() -> Vec<Role> {
    use Capability as C;
    let base = vec![
        C::VIEW_CHANNEL,
        C::READ_HISTORY,
        C::SEND_MESSAGES,
        C::CONNECT,
        C::SPEAK,
    ];
    let mut moderator = base.clone();
    moderator.extend([
        C::MANAGE_MESSAGES,
        C::MOVE_MEMBERS,
        C::MUTE_MEMBERS,
        C::DEAFEN_MEMBERS,
        C::DISCONNECT_MEMBERS,
        C::KICK_MEMBERS,
    ]);
    let role = |name: &str, position, permissions| Role {
        name: name.into(),
        position,
        permissions,
        ..Role::default()
    };
    let administrator = Role {
        deletion_protected: true,
        ..role("Administrator", 3, vec![C::ADMINISTRATOR])
    };
    vec![
        role("Member", 1, base),
        role("Moderator", 2, moderator),
        administrator,
    ]
}

/// The channels (zero is the server-wide chat scope) that someone could view
/// before and cannot view after. It counts offline identities and individual
/// exceptions, not only connected members; guest zero stands for everyone
/// who holds no role.
pub fn revoked_read_scopes(before: &RoleEvaluator, after: &RoleEvaluator) -> Vec<i64> {
    let mut users = BTreeSet::from([0, before.policy.owner_id, after.policy.owner_id]);
    let mut scopes = BTreeSet::from([0]);
    for evaluator in [before, after] {
        users.extend(evaluator.members.keys());
        for (id, channel) in &evaluator.channels {
            scopes.insert(*id);
            users.extend(
                channel
                    .overrides
                    .iter()
                    .map(|o| o.user_id)
                    .filter(|id| *id > 0),
            );
        }
    }
    let view = &Capability::VIEW_CHANNEL;
    let revoked = |scope: &i64| {
        users
            .iter()
            .any(|u| before.allows(*u, *scope, view) && !after.allows(*u, *scope, view))
    };
    scopes.into_iter().filter(revoked).collect()
}

impl RoleEvaluator {
    /// The roles of a member from the highest down. Everyone is implicit and
    /// has no chip; this order plays no part in evaluation.
    pub fn member_appearance(&self, user_id: i64) -> Vec<RoleAppearance> {
        let appearance = |id: &i64| {
            let r = &self.roles[id];
            let (name, color, icon) = (r.name.clone(), r.color.clone(), r.icon.clone());
            RoleAppearance {
                id: r.id,
                name,
                position: r.position,
                color,
                icon,
                hoist: r.hoist,
            }
        };
        let mut roles: Vec<_> = self.member_roles(user_id).iter().map(appearance).collect();
        roles.sort_by_key(|r| std::cmp::Reverse(r.position));
        roles
    }

    /// The whole nested management projection, if it has at most `limit`
    /// items. Grants, role assignments and overrides count as items.
    pub fn bounded_policy(&self, ctx: &dyn Context, limit: i64) -> Result<RolePolicy, Error> {
        let p = &self.policy;
        let lists = [p.roles.len(), p.members.len(), p.channels.len()].into_iter();
        let nested = (p.roles.iter().map(|r| r.permissions.len()))
            .chain(p.members.iter().map(|m| m.role_ids.len()))
            .chain(p.channels.iter().map(|ch| ch.overrides.len()));
        let mut left = limit;
        for count in lists.chain(nested) {
            ctx.check()?;
            let count = i64::try_from(count).unwrap_or(i64::MAX);
            if count > left {
                return Err(Error::Unavailable(None));
            }
            left -= count;
        }
        Ok(p.clone())
    }
}
