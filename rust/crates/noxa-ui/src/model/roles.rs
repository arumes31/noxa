//! What the Roles tab shows besides the roles: a new role and the members.

/// Rights a new role starts with.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RoleTemplate {
    #[default]
    Blank,
    Member,
    Moderator,
    /// Only the owner may create it.
    Administrator,
}

impl RoleTemplate {
    pub const ALL: [Self; 4] = [
        Self::Blank,
        Self::Member,
        Self::Moderator,
        Self::Administrator,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Blank => "No rights",
            Self::Member => "Member",
            Self::Moderator => "Moderator",
            Self::Administrator => "Administrator",
        }
    }
}

/// Something done in the Roles tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolesAction {
    /// Creates the role described by `RolesPanel::new_name` and `new_template`.
    Create,
    Delete(i64),
    Move {
        role_id: i64,
        up: bool,
    },
    /// Puts back the names, colours and rights the server has.
    Discard,
    SearchMembers,
    MoreMembers,
    /// Opens the tab with this member already searched for.
    ShowMember(String),
    SetMember {
        unique_id: String,
        role_id: i64,
        has: bool,
    },
    TransferOwner(String),
}

/// Asked in the tab before it is done.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RolesQuestion {
    Delete(i64),
    TransferOwner(String),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RoleMemberRow {
    /// Zero for a guest who never had a role.
    pub user_id: i64,
    pub unique_id: String,
    pub name: String,
    pub role_ids: Vec<i64>,
    pub manageable: bool,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RolesPanel {
    /// A request is on its way; nothing else can be changed until then.
    pub busy: bool,
    /// The local user owns the server.
    pub is_owner: bool,
    pub owner_id: i64,
    /// The roles as the server has them; `AdminPanelState::roles` is edited.
    pub saved: Vec<super::AdminRoleEntry>,
    pub new_name: String,
    pub new_template: RoleTemplate,
    pub question: Option<RolesQuestion>,
    pub member_search: String,
    /// `None` until a search was answered.
    pub members: Option<Vec<RoleMemberRow>>,
    pub more_members: bool,
}
