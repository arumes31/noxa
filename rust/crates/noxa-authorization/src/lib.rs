//! Roles, channel overrides and the changes to them: who may do what, and
//! where. The port of `internal/authorization/`.

mod authority;
mod capabilities;
mod channel_changes;
mod error;
mod go_json;
mod impact;
mod role_changes;
mod role_icons;
mod roles;
mod views;

pub use authority::{Authority, CommitError, PolicyBackend, Validate};
pub use capabilities::{Capability, CapabilityInfo, capabilities};
pub use channel_changes::{ChannelChangeKind, ChannelTreeChange, apply_channel_tree_change};
pub use error::{Background, Context, Error};
pub use impact::{
    AccessImpactChange, ChannelAccessImpact, MemberAccessImpact, RoleAccessImpact,
    preview_channel_access_in_scope, preview_channel_tree_in_scope,
};
pub use role_changes::{RoleChange, RoleChangeKind, apply_role_change};
pub use role_icons::{
    IconError, MAX_ROLE_ICON_BYTES, MAX_ROLE_ICON_DIMENSION, MAX_ROLE_ICON_IMAGES_ENCODED,
};
pub use roles::{
    ChannelPolicy, OverrideEffect, PolicyError, Reason, Role, RoleDecision, RoleEvaluator,
    RoleMember, RoleOverride, RolePolicy,
};
pub use views::{
    MemberIdentity, MemberPage, MemberQuery, RoleAppearance, revoked_read_scopes, starter_roles,
};
