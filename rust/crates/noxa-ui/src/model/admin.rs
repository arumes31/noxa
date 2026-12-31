//! Administration panel tabs, rows and panel state.

use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// Admin / server management modal tab.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdminTab {
    #[default]
    Roles,
    Moderation,
    AuditLog,
    Webhooks,
    ChannelInvites,
}

impl AdminTab {
    pub const ALL: &'static [AdminTab] = &[
        Self::Roles,
        Self::Moderation,
        Self::AuditLog,
        Self::Webhooks,
        Self::ChannelInvites,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Roles => "Roles",
            Self::Moderation => "Moderation",
            Self::AuditLog => "Audit Log",
            Self::Webhooks => "Webhooks",
            Self::ChannelInvites => "Channel Invites",
        }
    }
}

/// Editable role summary in the Admin panel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AdminRoleEntry {
    pub id: String,
    pub name: String,
    pub color_hex: String,
    pub member_count: u32,
    pub capabilities: Vec<(String, bool)>,
    /// Capabilities that the server would refuse to add.
    pub locked: Vec<String>,
    pub hoist: bool,
    pub mentionable: bool,
    /// Protected from deletion.
    pub protected: bool,
    /// The role that everybody has.
    pub everyone: bool,
    /// The local user may not change this role.
    pub read_only: bool,
    pub can_move_up: bool,
    pub can_move_down: bool,
}

/// Active ban entry in the Moderation tab.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BanEntry {
    pub id: String,
    pub target_name: String,
    pub reason: String,
    pub expires_at: String,
}

/// Audit log row in the Admin panel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditLogEntry {
    pub id: i64,
    pub timestamp: String,
    pub actor: String,
    pub action: String,
    pub detail: String,
}

/// Webhook summary in the Admin panel.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WebhookEntry {
    pub id: String,
    pub name: String,
    pub channel_name: String,
    pub enabled: bool,
}

/// Address and token of a webhook that was just created. The server gives the
/// token out once, so it is neither saved nor printed.
#[derive(Clone, PartialEq, Eq)]
pub struct NewWebhook {
    pub id: i64,
    pub name: String,
    pub token: Zeroizing<String>,
    /// Port of the server's internal HTTP listener.
    pub health_port: i64,
}

impl std::fmt::Debug for NewWebhook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewWebhook")
            .field("id", &self.id)
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

/// Admin / Roles / Moderation / Audit / Webhooks / Invites modal state.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdminPanelState {
    pub active_tab: AdminTab,
    pub roles: Vec<AdminRoleEntry>,
    pub selected_role_id: Option<String>,
    #[serde(skip)]
    pub role_tools: super::RolesPanel,
    pub bans: Vec<BanEntry>,
    pub ban_filter: String,
    pub audit_entries: Vec<AuditLogEntry>,
    pub audit_filter: String,
    #[serde(default)]
    pub audit_loading: bool,
    /// The server has no older entries.
    #[serde(default)]
    pub audit_complete: bool,
    pub webhooks: Vec<WebhookEntry>,
    pub new_webhook_name: String,
    /// The server has not answered the last creation yet.
    #[serde(default)]
    pub creating_webhook: bool,
    #[serde(skip)]
    pub new_webhook: Option<NewWebhook>,
    pub invite_channel_id: i64,
    /// Kind chosen for the next invite.
    pub invite_access_kind: String,
    /// Kind of the invite that is live on the server; empty when unknown.
    #[serde(default)]
    pub invite_link_access: String,
    pub invite_url: String,
    pub invite_active: bool,
    pub status_message: Option<String>,
}

impl AdminPanelState {
    pub fn roles_are_edited(&self) -> bool {
        let saved = &self.role_tools.saved;
        !saved.is_empty() && self.roles != *saved
    }

    /// A change loads the roles again, which would drop unsaved edits.
    pub fn can_change_roles(&self) -> bool {
        !self.role_tools.busy && !self.roles_are_edited()
    }

    /// One webhook at a time, so that no token is replaced before it was seen.
    pub const fn can_create_webhook(&self) -> bool {
        !self.creating_webhook && self.new_webhook.is_none()
    }
}
