//! Channel access editor: who may do what in a channel. The bridge fills the
//! rows from the server's roles; the view only shows them and names the clicks.

use serde::{Deserialize, Serialize};

/// Whose rules the editor shows one by one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum AccessSubject {
    Role(i64),
    Member(i64),
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessEffect {
    #[default]
    Inherit,
    Allow,
    Deny,
}

impl AccessEffect {
    pub const ALL: [Self; 3] = [Self::Inherit, Self::Allow, Self::Deny];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Inherit => "Inherit",
            Self::Allow => "Allow",
            Self::Deny => "Deny",
        }
    }
}

/// Ready-made rules for everyone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessPreset {
    Public,
    Private,
    ReadOnly,
    ListenOnly,
}

impl AccessPreset {
    pub const ALL: [Self; 4] = [
        Self::Public,
        Self::Private,
        Self::ReadOnly,
        Self::ListenOnly,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Public => "Public",
            Self::Private => "Private",
            Self::ReadOnly => "Read only",
            Self::ListenOnly => "Listen only",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRole {
    pub id: i64,
    pub name: String,
    pub hint: String,
}

/// One switch of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessCell {
    pub allowed: bool,
    /// The channel has an own rule here instead of the one of the role.
    pub custom: bool,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRow {
    pub label: String,
    /// In the order of [`ChannelAccessState::roles`].
    pub cells: Vec<AccessCell>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessRule {
    pub capability: String,
    pub label: String,
    pub effect: AccessEffect,
    pub enabled: bool,
}

/// Something with a name that can be chosen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessChoice<T> {
    pub value: T,
    pub label: String,
    pub enabled: bool,
}

/// What the unsaved rules change for one role or member.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccessImpact {
    pub name: String,
    pub changes: Vec<String>,
}

/// A question inside the editor, so that the draft stays behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessQuestion {
    /// Replace the own rules by those of the parent; lists what that changes.
    Sync(Vec<String>),
    Reload,
    Close,
    /// Save although the effect on this many members was not shown.
    Save(usize),
}

/// State of the access editor. It belongs to the server tab it was opened on.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelAccessState {
    pub tab_id: String,
    pub channel_id: i64,
    pub channel_name: String,
    pub loaded: bool,
    /// Loading or saving; nothing can be changed meanwhile.
    pub busy: bool,
    pub dirty: bool,
    /// The effect of exactly this draft is on the screen. Saving needs it.
    pub reviewed: bool,
    /// The server has newer rules than the ones shown.
    pub outdated: bool,
    pub error: Option<String>,
    pub notice: Option<String>,
    /// Off until the server said whose rules the user may remove.
    pub can_reset: bool,
    /// The rules that the last reset had to keep.
    pub kept: Option<String>,
    pub question: Option<AccessQuestion>,
    pub synced: bool,
    pub can_sync: bool,
    pub roles: Vec<AccessRole>,
    pub rows: Vec<AccessRow>,
    pub presets: Vec<AccessChoice<AccessPreset>>,
    pub subject: Option<AccessSubject>,
    pub subjects: Vec<AccessChoice<AccessSubject>>,
    /// Why the rules of the subject cannot be changed.
    pub subject_note: Option<String>,
    pub rules: Vec<AccessRule>,
    pub search: String,
    pub search_note: Option<String>,
    pub found: Vec<AccessChoice<i64>>,
    /// The channel the effect is shown for: this one or one that follows it.
    pub scope: i64,
    pub scopes: Vec<AccessChoice<i64>>,
    pub impact: Vec<AccessImpact>,
    pub impact_note: Option<String>,
    pub check_capability: String,
    pub check_capabilities: Vec<AccessChoice<String>>,
    pub check_result: Option<String>,
}

impl ChannelAccessState {
    pub fn can_edit(&self) -> bool {
        self.loaded && !self.busy && !self.outdated && self.question.is_none()
    }

    pub fn can_save(&self) -> bool {
        self.can_edit() && self.dirty && self.reviewed
    }
}

/// Everything that can be done in the access editor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccessAction {
    /// Flips a switch of the table.
    Toggle {
        row: usize,
        role_id: i64,
    },
    /// Removes the own rule behind a switch.
    ResetCell {
        row: usize,
        role_id: i64,
    },
    SetRule {
        capability: String,
        effect: AccessEffect,
    },
    Preset(AccessPreset),
    SelectSubject(AccessSubject),
    SearchMembers,
    SelectScope(i64),
    /// Follow the parent channel, or stop doing so.
    ToggleSync,
    Answer(bool),
    /// Removes all own rules the user may change.
    ResetAll,
    Discard,
    Reload,
    Review,
    Check,
    Save,
    Close,
}
