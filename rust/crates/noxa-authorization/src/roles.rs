//! The committed policy, its validation and the evaluation of one capability.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::capabilities::{Capability, capability_info, wire_name};
use crate::go_json;
use crate::role_icons::{IconError, MAX_ROLE_ICON_IMAGES_ENCODED, validate_role_icon};

/// Grants server-wide capabilities; a missing grant never negates another role.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Role {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub name: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub position: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub color: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub icon: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon_image: Option<String>,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub hoist: bool,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub mentionable: bool,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub deletion_protected: bool,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub permissions: Vec<Capability>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleMember {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub user_id: i64,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub role_ids: Vec<i64>,
}

wire_name! {
    /// What an override does. No override means "inherit".
    OverrideEffect { ALLOW = "allow", DENY = "deny" }
}

/// Has exactly one subject: a role or a user.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleOverride {
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "go_json::is_zero"
    )]
    pub role_id: i64,
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "go_json::is_zero"
    )]
    pub user_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub capability: Capability,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub effect: OverrideEffect,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChannelPolicy {
    #[serde(
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "String::is_empty"
    )]
    pub system_kind: String,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub channel_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub parent_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub synced: bool,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub overrides: Vec<RoleOverride>,
}

/// A consistent committed authorization snapshot. User ids are authenticated
/// database ids; zero is the anonymous guest and never an owner.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RolePolicy {
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub revision: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub owner_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub everyone_id: i64,
    #[serde(deserialize_with = "go_json::null_is_zero")]
    pub default_member_role_id: i64,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub roles: Vec<Role>,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub members: Vec<RoleMember>,
    #[serde(
        deserialize_with = "go_json::list",
        serialize_with = "go_json::write_list"
    )]
    pub channels: Vec<ChannelPolicy>,
}

/// Why a policy is not a valid snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PolicyError {
    Configuration,
    Role(i64),
    RoleIcon(i64, IconError),
    RoleImages,
    DuplicateRole(i64),
    RoleCapability(Capability),
    EveryoneRole,
    DefaultMemberRole,
    Member,
    DuplicateMember,
    MemberRole,
    Channel,
    DuplicateChannel,
    ChannelOverride,
    UnknownOverrideRole,
    ChannelParentChain,
}

impl fmt::Display for PolicyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration => f.write_str("invalid authorization configuration"),
            Self::Role(id) => write!(f, "invalid role {id}"),
            Self::RoleIcon(id, error) => write!(f, "role {id}: {error}"),
            Self::RoleImages => f.write_str("role images exceed server limit"),
            Self::DuplicateRole(id) => write!(f, "duplicate role {id}"),
            Self::RoleCapability(capability) => {
                let quoted = noxa_gocompat_strconv::quote(capability.as_str().as_bytes());
                write!(f, "invalid role capability {quoted}")
            }
            Self::EveryoneRole => f.write_str("invalid everyone role"),
            Self::DefaultMemberRole => f.write_str("invalid default member role"),
            Self::Member => f.write_str("invalid member"),
            Self::DuplicateMember => f.write_str("duplicate member"),
            Self::MemberRole => f.write_str("invalid member role"),
            Self::Channel => f.write_str("invalid channel policy"),
            Self::DuplicateChannel => f.write_str("duplicate channel policy"),
            Self::ChannelOverride => f.write_str("invalid channel override"),
            Self::UnknownOverrideRole => f.write_str("unknown override role"),
            Self::ChannelParentChain => f.write_str("invalid channel parent chain"),
        }
    }
}

impl std::error::Error for PolicyError {}

/// Declares the reasons with their texts, so that the list of all of them
/// cannot miss one.
macro_rules! reasons {
    ($($variant:ident = $text:literal),* $(,)?) => {
        /// Why a capability is granted or not.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Reason {
            $($variant),*
        }

        impl Reason {
            /// Every reason.
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $text),*
                }
            }
        }
    };
}

reasons! {
    NotGranted = "not_granted",
    InvalidContext = "invalid_context",
    InvalidScope = "invalid_scope",
    UnknownChannel = "unknown_channel",
    HomeChannel = "home_channel",
    Owner = "owner",
    Administrator = "administrator",
    RoleGrant = "role_grant",
    EveryoneOverride = "everyone_override",
    RoleOverride = "role_override",
    MemberOverride = "member_override",
    Requires = "requires",
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleDecision {
    #[serde(default, deserialize_with = "go_json::null_is_zero")]
    pub allowed: bool,
    pub reason: Reason,
    /// The roles that decided, lowest id first.
    #[serde(
        default,
        deserialize_with = "go_json::list",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub role_ids: Vec<i64>,
    /// The channel whose overrides decided, or zero.
    #[serde(
        default,
        deserialize_with = "go_json::null_is_zero",
        skip_serializing_if = "go_json::is_zero"
    )]
    pub channel_id: i64,
    /// The capability whose absence denied this one.
    #[serde(
        default,
        deserialize_with = "go_json::opt_capability",
        skip_serializing_if = "go_json::opt_capability_is_empty"
    )]
    pub requirement: Option<Capability>,
    #[serde(default, deserialize_with = "go_json::null_is_zero")]
    pub revision: i64,
}

/// A validated, private snapshot. It never changes, so it can be read from
/// many threads. A clone shares it: the voice path takes one per packet, and a
/// policy with role icons is megabytes large.
#[derive(Clone, Debug)]
pub struct RoleEvaluator {
    pub(crate) policy: Arc<RolePolicy>,
    pub(crate) roles: Arc<HashMap<i64, Role>>,
    pub(crate) members: Arc<HashMap<i64, Vec<i64>>>,
    pub(crate) channels: Arc<HashMap<i64, ChannelPolicy>>,
}

fn valid_color(color: &str) -> bool {
    let hex = color.strip_prefix('#').unwrap_or("");
    color.is_empty() || (hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Media and chat never happen in the home channel, which only anchors presence.
const HOME_DENIED: [Capability; 15] = [
    Capability::CONNECT,
    Capability::SPEAK,
    Capability::SHARE_CAMERA,
    Capability::SHARE_SCREEN,
    Capability::WHISPER,
    Capability::PRIORITY_SPEAKER,
    Capability::RECORD_CHANNEL,
    Capability::READ_HISTORY,
    Capability::SEND_MESSAGES,
    Capability::MENTION_EVERYONE,
    Capability::MANAGE_MESSAGES,
    Capability::BYPASS_SLOWMODE,
    Capability::UPLOAD_FILES,
    Capability::DOWNLOAD_FILES,
    Capability::MANAGE_FILES,
];

impl RoleEvaluator {
    pub fn new(policy: RolePolicy) -> Result<Self, PolicyError> {
        let p = policy;
        if p.revision < 1 || p.owner_id < 1 || p.everyone_id < 1 {
            return Err(PolicyError::Configuration);
        }
        let mut roles: HashMap<i64, Role> = HashMap::new();
        let mut positions = HashSet::new();
        let mut image_bytes = 0;
        for r in &p.roles {
            if r.id < 1
                || r.name.trim().is_empty()
                || r.name.len() > 100
                || r.position < 0
                || positions.contains(&r.position)
                || r.name.contains(char::is_control)
                || !valid_color(&r.color)
                || r.icon.chars().count() > 16
                || r.icon.contains(char::is_control)
            {
                return Err(PolicyError::Role(r.id));
            }
            validate_role_icon(r.icon_image.as_deref())
                .map_err(|error| PolicyError::RoleIcon(r.id, error))?;
            image_bytes += r.icon_image.as_ref().map_or(0, String::len);
            if image_bytes > MAX_ROLE_ICON_IMAGES_ENCODED {
                return Err(PolicyError::RoleImages);
            }
            if roles.contains_key(&r.id) {
                return Err(PolicyError::DuplicateRole(r.id));
            }
            positions.insert(r.position);
            let mut seen = HashSet::new();
            for c in &r.permissions {
                if capability_info(c).is_none() || !seen.insert(c) {
                    return Err(PolicyError::RoleCapability(c.clone()));
                }
            }
            roles.insert(r.id, r.clone());
        }
        let is_admin = |r: &Role| r.permissions.contains(&Capability::ADMINISTRATOR);
        if !roles
            .get(&p.everyone_id)
            .is_some_and(|r| r.position == 0 && !is_admin(r))
        {
            return Err(PolicyError::EveryoneRole);
        }
        if p.default_member_role_id != 0
            && !roles
                .get(&p.default_member_role_id)
                .is_some_and(|r| r.id != p.everyone_id && !is_admin(r))
        {
            return Err(PolicyError::DefaultMemberRole);
        }
        let mut members = HashMap::new();
        for m in &p.members {
            if m.user_id < 1 {
                return Err(PolicyError::Member);
            }
            if members.contains_key(&m.user_id) {
                return Err(PolicyError::DuplicateMember);
            }
            let mut seen = HashSet::new();
            for id in &m.role_ids {
                if !roles.contains_key(id) || !seen.insert(id) || *id == p.everyone_id {
                    return Err(PolicyError::MemberRole);
                }
            }
            members.insert(m.user_id, m.role_ids.clone());
        }
        let mut channels = HashMap::new();
        for ch in &p.channels {
            if ch.channel_id < 1 || ch.parent_id < 0 || (ch.synced && !ch.overrides.is_empty()) {
                return Err(PolicyError::Channel);
            }
            if channels.contains_key(&ch.channel_id) {
                return Err(PolicyError::DuplicateChannel);
            }
            let mut seen = HashSet::new();
            for o in &ch.overrides {
                let known = capability_info(&o.capability).is_some_and(|info| info.channel);
                let effect = o.effect == OverrideEffect::ALLOW || o.effect == OverrideEffect::DENY;
                // Exactly one subject, and no negative id.
                let subject =
                    (o.role_id > 0) != (o.user_id > 0) && o.role_id >= 0 && o.user_id >= 0;
                if !known
                    || !subject
                    || !effect
                    || seen.contains(&(o.role_id, o.user_id, &o.capability))
                {
                    return Err(PolicyError::ChannelOverride);
                }
                if o.role_id > 0 && !roles.contains_key(&o.role_id) {
                    return Err(PolicyError::UnknownOverrideRole);
                }
                seen.insert((o.role_id, o.user_id, &o.capability));
            }
            channels.insert(ch.channel_id, ch.clone());
        }
        validate_channel_ancestry(&channels)?;
        Ok(Self {
            policy: Arc::new(p),
            roles: Arc::new(roles),
            members: Arc::new(members),
            channels: Arc::new(channels),
        })
    }

    pub(crate) fn allows(&self, user_id: i64, channel_id: i64, capability: &Capability) -> bool {
        self.evaluate(user_id, channel_id, capability).allowed
    }

    /// The policy of the revision this evaluator holds.
    pub fn policy(&self) -> &RolePolicy {
        &self.policy
    }

    pub(crate) fn member_roles(&self, user_id: i64) -> &[i64] {
        self.members.get(&user_id).map_or(&[], Vec::as_slice)
    }

    fn has(&self, role_id: i64, capability: &Capability) -> bool {
        self.roles
            .get(&role_id)
            .is_some_and(|r| r.permissions.contains(capability))
    }

    fn decide(
        &self,
        allowed: bool,
        reason: Reason,
        role_ids: Vec<i64>,
        channel_id: i64,
    ) -> RoleDecision {
        let revision = self.policy.revision;
        RoleDecision {
            allowed,
            reason,
            role_ids,
            channel_id,
            requirement: None,
            revision,
        }
    }

    /// Resolves capabilities only. Session, moderation, resource limits and
    /// the hierarchy between members remain checks of the action itself.
    pub fn evaluate(&self, user_id: i64, channel_id: i64, capability: &Capability) -> RoleDecision {
        self.evaluate_as(user_id, self.member_roles(user_id), channel_id, capability)
    }

    /// `evaluate` for a user who holds `member_roles` instead of their own.
    pub(crate) fn evaluate_as(
        &self,
        user_id: i64,
        member_roles: &[i64],
        channel_id: i64,
        capability: &Capability,
    ) -> RoleDecision {
        let mut d = self.decide(false, Reason::NotGranted, Vec::new(), 0);
        let Some(info) = capability_info(capability).filter(|_| user_id >= 0 && channel_id >= 0)
        else {
            d.reason = Reason::InvalidContext;
            return d;
        };
        if channel_id > 0 && !info.channel {
            d.reason = Reason::InvalidScope;
            return d;
        }
        let channel = self.channels.get(&channel_id);
        if channel_id != 0 && channel.is_none() {
            d.reason = Reason::UnknownChannel;
            return d;
        }
        if channel.is_some_and(|ch| ch.system_kind == "home") {
            // A presence anchor, never a media or chat scope, even for owners.
            if *capability == Capability::VIEW_CHANNEL {
                return self.decide(true, Reason::HomeChannel, Vec::new(), 0);
            }
            if HOME_DENIED.contains(capability) {
                d.reason = Reason::HomeChannel;
                return d;
            }
        }
        if user_id == self.policy.owner_id {
            return self.decide(true, Reason::Owner, Vec::new(), 0);
        }
        for &id in [self.policy.everyone_id].iter().chain(member_roles) {
            if self.has(id, &Capability::ADMINISTRATOR) {
                return self.decide(true, Reason::Administrator, vec![id], 0);
            }
            if self.has(id, capability) {
                d.allowed = true;
                d.reason = Reason::RoleGrant;
                d.role_ids.push(id);
            }
        }
        if let Some(channel) = channel {
            let overrides = self.effective_overrides(channel_id);
            let source = self.override_source(channel).channel_id;
            let named = |o: &&RoleOverride| o.capability == *capability;
            let everyone = self.policy.everyone_id;
            for o in overrides
                .iter()
                .filter(named)
                .filter(|o| o.role_id == everyone)
            {
                let allowed = o.effect == OverrideEffect::ALLOW;
                d = self.decide(allowed, Reason::EveryoneOverride, vec![o.role_id], source);
            }
            let (mut allows, mut denies) = (Vec::new(), Vec::new());
            for o in overrides.iter().filter(named) {
                if o.role_id == everyone || !member_roles.contains(&o.role_id) {
                    continue;
                }
                if o.effect == OverrideEffect::ALLOW {
                    allows.push(o.role_id);
                } else {
                    denies.push(o.role_id);
                }
            }
            if !denies.is_empty() {
                d = self.decide(false, Reason::RoleOverride, denies, source);
            }
            if !allows.is_empty() {
                d = self.decide(true, Reason::RoleOverride, allows, source);
            }
            for o in overrides.iter().filter(named) {
                if user_id > 0 && o.user_id == user_id {
                    let allowed = o.effect == OverrideEffect::ALLOW;
                    d = self.decide(allowed, Reason::MemberOverride, Vec::new(), source);
                }
            }
        }
        d.role_ids.sort_unstable();
        if d.allowed {
            for required in info.requires {
                let mut prerequisite =
                    self.evaluate_as(user_id, member_roles, channel_id, required);
                if !prerequisite.allowed {
                    prerequisite.reason = Reason::Requires;
                    prerequisite.requirement = Some(required.clone());
                    return prerequisite;
                }
            }
        }
        d
    }

    /// The channel whose overrides count for `channel`: the nearest ancestor
    /// that is not synced to its parent, or the channel itself.
    fn override_source<'a>(&'a self, mut channel: &'a ChannelPolicy) -> &'a ChannelPolicy {
        while channel.synced && channel.parent_id != 0 {
            channel = &self.channels[&channel.parent_id];
        }
        channel
    }

    /// The overrides that count in a channel, for the channel access editor.
    /// It grants no access; the caller authorizes reading the policy.
    pub fn effective_overrides(&self, channel_id: i64) -> &[RoleOverride] {
        match self.channels.get(&channel_id) {
            Some(channel) => &self.override_source(channel).overrides,
            None => &[],
        }
    }

    /// The highest position among the roles of a member, zero without roles.
    pub fn highest_role(&self, user_id: i64) -> i64 {
        let positions = self
            .member_roles(user_id)
            .iter()
            .map(|id| self.roles[id].position);
        positions.max().unwrap_or(0)
    }

    fn outranks(&self, actor_id: i64, target_id: i64, peers: bool) -> bool {
        let owner = self.policy.owner_id;
        if actor_id < 1 || target_id < 0 || actor_id == target_id || target_id == owner {
            return false;
        }
        let (actor, target) = (self.highest_role(actor_id), self.highest_role(target_id));
        actor_id == owner || actor > target || (peers && actor == target)
    }

    /// The hierarchy guard, not a grant of the action itself.
    pub fn can_manage_member(&self, actor_id: i64, target_id: i64) -> bool {
        self.outranks(actor_id, target_id, false)
    }

    /// A hierarchy guard that lets peers move one another. Callers still
    /// require `MOVE_MEMBERS` in both the source and the destination.
    pub fn can_move_member(&self, actor_id: i64, target_id: i64) -> bool {
        self.outranks(actor_id, target_id, true)
    }

    pub fn can_manage_role(&self, actor_id: i64, role_id: i64) -> bool {
        let Some(r) = self.roles.get(&role_id).filter(|_| actor_id >= 1) else {
            return false;
        };
        actor_id == self.policy.owner_id
            || (role_id != self.policy.everyone_id
                && self
                    .evaluate(actor_id, 0, &Capability::MANAGE_ROLES)
                    .allowed
                && self.highest_role(actor_id) > r.position
                && !r.permissions.contains(&Capability::ADMINISTRATOR))
    }

    /// Authorizes only a role override in the given channel, not changing the
    /// role or assigning it. Scope zero is the server baseline used when a new
    /// root channel is prepared.
    pub fn can_manage_channel_role(&self, actor_id: i64, channel_id: i64, role_id: i64) -> bool {
        if actor_id < 1
            || channel_id < 0
            || !self
                .evaluate(actor_id, channel_id, &Capability::MANAGE_CHANNEL_ACCESS)
                .allowed
        {
            return false;
        }
        let Some(r) = self.roles.get(&role_id) else {
            return false;
        };
        actor_id == self.policy.owner_id
            || (!r.permissions.contains(&Capability::ADMINISTRATOR)
                && (role_id == self.policy.everyone_id || self.highest_role(actor_id) > r.position))
    }
}

/// Rejects unknown parents and cycles. Every channel is walked once because
/// finished chains are remembered.
fn validate_channel_ancestry(channels: &HashMap<i64, ChannelPolicy>) -> Result<(), PolicyError> {
    // false while the chain through a channel is being walked, true once valid.
    let mut state: HashMap<i64, bool> = HashMap::new();
    let mut path = Vec::new();
    for &start in channels.keys() {
        path.clear();
        let mut id = start;
        while id != 0 && state.get(&id) != Some(&true) {
            let Some(channel) = channels.get(&id).filter(|_| !state.contains_key(&id)) else {
                return Err(PolicyError::ChannelParentChain);
            };
            state.insert(id, false);
            path.push(id);
            id = channel.parent_id;
        }
        for id in &path {
            state.insert(*id, true);
        }
    }
    Ok(())
}
