//! Role, channel-access, member-voice, and access-impact control wire types
//! (port of `roles.go`, `role_channels.go`, `role_assets.go`, `role_bans.go`,
//! `access_impact.go`).

use noxa_authorization::{
    Capability, ChannelChangeKind, ChannelTreeChange, Reason, RoleChange, RoleDecision,
    RoleOverride, RolePolicy,
};

use crate::wire_json::wire_struct;

/// Owned wire representation of `authorization.CapabilityInfo` (convertible
/// from `&noxa_authorization::CapabilityInfo`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CapabilityInfo {
    pub key: Capability,
    pub group: String,
    pub en: String,
    pub de: String,
    pub channel: bool,
    pub requires: Vec<Capability>,
}

impl From<&noxa_authorization::CapabilityInfo> for CapabilityInfo {
    fn from(info: &noxa_authorization::CapabilityInfo) -> Self {
        Self {
            key: info.key.clone(),
            group: info.group.to_string(),
            en: info.english.to_string(),
            de: info.german.to_string(),
            channel: info.channel,
            requires: info.requires.to_vec(),
        }
    }
}

wire_struct!(CapabilityInfo {
    key: "key",
    group: "group",
    en: "en",
    de: "de",
    channel: "channel",
    requires: "requires"(omit),
});

// --- access_impact.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelAccessPreview {
    pub scope_channel_id: i64,
    pub change: RoleChange,
    pub tree: Option<ChannelTreeChange>,
    pub user_ids: Vec<i64>,
}

wire_struct!(ChannelAccessPreview {
    scope_channel_id: "scope_channel_id"(omit),
    change: "change",
    tree: "tree"(omit),
    user_ids: "user_ids",
});

// --- role_assets.go & role_bans.go ---

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoleChannelIconSaved {
    pub channel_id: i64,
}

wire_struct!(RoleChannelIconSaved {
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoleBanRemoved {
    pub ban_id: i64,
}

wire_struct!(RoleBanRemoved { ban_id: "ban_id" });

// --- role_channels.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelQuery {
    pub kind: ChannelChangeKind,
    pub channel_id: i64,
}

wire_struct!(RoleChannelQuery {
    kind: "kind",
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelSettings {
    pub name: String,
    pub topic: String,
    pub description: String,
    pub order_index: i64,
    pub max_clients: i64,
    pub slow_mode_seconds: i64,
    pub opus_bitrate: i64,
    pub opus_fec: bool,
    pub opus_dtx: bool,
    pub opus_stereo: bool,
}

wire_struct!(RoleChannelSettings {
    name: "name",
    topic: "topic",
    description: "description",
    order_index: "order_index",
    max_clients: "max_clients",
    slow_mode_seconds: "slow_mode_seconds",
    opus_bitrate: "opus_bitrate",
    opus_fec: "opus_fec",
    opus_dtx: "opus_dtx",
    opus_stereo: "opus_stereo",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelOption {
    pub id: i64,
    pub name: String,
    pub can_sync: bool,
}

wire_struct!(RoleChannelOption {
    id: "id",
    name: "name",
    can_sync: "can_sync",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelState {
    pub impact_channel_ids: Vec<i64>,
    pub capabilities: Vec<CapabilityInfo>,
    pub revision: i64,
    pub channel_id: i64,
    pub name: String,
    pub settings: RoleChannelSettings,
    pub affected_channels: i64,
    pub supports_text_channels: bool,
    pub can_create_permanent: bool,
    pub can_create_temporary: bool,
    pub can_manage_access: bool,
    pub everyone_id: i64,
    pub roles: Vec<RoleChannelOption>,
    pub grantable_capabilities: Vec<Capability>,
    pub destinations: Vec<RoleChannelOption>,
}

wire_struct!(RoleChannelState {
    impact_channel_ids: "impact_channel_ids",
    capabilities: "capabilities",
    revision: "revision",
    channel_id: "channel_id",
    name: "name",
    settings: "settings",
    affected_channels: "affected_channels",
    supports_text_channels: "supports_text_channels",
    can_create_permanent: "can_create_permanent",
    can_create_temporary: "can_create_temporary",
    can_manage_access: "can_manage_access",
    everyone_id: "everyone_id",
    roles: "roles"(array),
    grantable_capabilities: "grantable_capabilities"(array),
    destinations: "destinations"(array),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelAccess {
    pub synced: bool,
    pub overrides: Vec<RoleOverride>,
}

wire_struct!(RoleChannelAccess {
    synced: "synced",
    overrides: "overrides",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleChannelChange {
    pub kind: ChannelChangeKind,
    pub expected_revision: i64,
    pub channel_id: i64,
    pub parent_id: i64,
    pub sync_to_parent: bool,
    pub order_index: Option<i32>,
    pub access: Option<RoleChannelAccess>,
    pub settings: Option<RoleChannelSettings>,
    pub channel_type: i64,
    pub text_only: bool,
    pub password: String,
    pub set_password: bool,
}

wire_struct!(RoleChannelChange {
    kind: "kind",
    expected_revision: "expected_revision",
    channel_id: "channel_id",
    parent_id: "parent_id",
    sync_to_parent: "sync_to_parent",
    order_index: "order_index"(omit),
    access: "access"(omit),
    settings: "settings"(omit),
    channel_type: "channel_type",
    text_only: "text_only"(omit),
    password: "password"(omit),
    set_password: "set_password"(omit),
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoleChannelResult {
    pub revision: i64,
    pub channel_id: i64,
    pub enforcement_pending: bool,
}

wire_struct!(RoleChannelResult {
    revision: "revision",
    channel_id: "channel_id",
    enforcement_pending: "enforcement_pending",
});

// --- roles.go ---

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberVoiceSet {
    pub client_id: String,
    pub channel_id: i64,
    pub muted: Option<bool>,
    pub deafened: Option<bool>,
}

wire_struct!(MemberVoiceSet {
    client_id: "client_id",
    channel_id: "channel_id",
    muted: "muted"(omit),
    deafened: "deafened"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberVoiceState {
    pub revision: i64,
    pub client_id: String,
    pub channel_id: i64,
    pub muted: bool,
    pub deafened: bool,
}

wire_struct!(MemberVoiceState {
    revision: "revision",
    client_id: "client_id",
    channel_id: "channel_id",
    muted: "muted",
    deafened: "deafened",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberDisconnect {
    pub client_id: String,
    pub channel_id: i64,
    pub reason: String,
}

wire_struct!(MemberDisconnect {
    client_id: "client_id",
    channel_id: "channel_id",
    reason: "reason"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberDisconnectResult {
    pub client_id: String,
    pub channel_id: i64,
}

wire_struct!(MemberDisconnectResult {
    client_id: "client_id",
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoleQuery {
    pub channel_id: i64,
}

wire_struct!(RoleQuery {
    channel_id: "channel_id",
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleState {
    pub impact_channel_ids: Vec<i64>,
    pub parent_access_available: bool,
    pub effective_overrides: Vec<RoleOverride>,
    pub parent_overrides: Vec<RoleOverride>,
    pub actor_id: i64,
    pub policy: RolePolicy,
    pub capabilities: Vec<CapabilityInfo>,
    pub manageable_role_ids: Vec<i64>,
    pub grantable_capabilities: Vec<Capability>,
}

wire_struct!(RoleState {
    impact_channel_ids: "impact_channel_ids",
    parent_access_available: "parent_access_available",
    effective_overrides: "effective_overrides",
    parent_overrides: "parent_overrides",
    actor_id: "actor_id",
    policy: "policy",
    capabilities: "capabilities",
    manageable_role_ids: "manageable_role_ids"(array),
    grantable_capabilities: "grantable_capabilities",
});

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RoleChangeResult {
    pub revision: i64,
    pub created_role_id: i64,
    pub enforcement_pending: bool,
}

wire_struct!(RoleChangeResult {
    revision: "revision",
    created_role_id: "created_role_id"(omit),
    enforcement_pending: "enforcement_pending"(omit),
});

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccessCheck {
    pub user_id: i64,
    pub channel_id: i64,
    pub capability: Capability,
    pub expected_revision: i64,
}

wire_struct!(AccessCheck {
    user_id: "user_id",
    channel_id: "channel_id",
    capability: "capability",
    expected_revision: "expected_revision",
});

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessCheckResult {
    pub decision: RoleDecision,
    pub can_manage_member: bool,
}

impl Default for AccessCheckResult {
    fn default() -> Self {
        Self {
            decision: RoleDecision {
                allowed: false,
                reason: Reason::NotGranted,
                role_ids: Vec::new(),
                channel_id: 0,
                requirement: None,
                revision: 0,
            },
            can_manage_member: false,
        }
    }
}

wire_struct!(AccessCheckResult {
    decision: "decision",
    can_manage_member: "can_manage_member",
});
