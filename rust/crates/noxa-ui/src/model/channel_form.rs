//! Channel dialog: create, edit and the password question before joining.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ChannelFormKind {
    #[default]
    JoinPassword,
    Create,
    Edit,
}

/// What saving an existing channel does with its password.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PasswordChange {
    #[default]
    Keep,
    Set,
    Remove,
}

impl PasswordChange {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Keep => "Do not change",
            Self::Set => "Set a new password",
            Self::Remove => "Remove the password",
        }
    }
}

/// State of the channel dialog. It belongs to the server tab it was opened on.
#[derive(Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelFormState {
    pub kind: ChannelFormKind,
    pub tab_id: String,
    pub channel_id: i64,
    pub channel_name: String,
    /// The current settings arrived, so saving cannot overwrite them blindly.
    pub loaded: bool,
    pub busy: bool,
    pub error: Option<String>,
    pub name: String,
    pub topic: String,
    pub description: String,
    pub text_only: bool,
    pub can_be_text: bool,
    /// The channel disappears when it is empty; the only kind some members may create.
    pub temporary: bool,
    pub password_change: PasswordChange,
    #[serde(skip)]
    pub password: String,
}

impl ChannelFormState {
    pub fn can_submit(&self) -> bool {
        if self.busy {
            return false;
        }
        match self.kind {
            ChannelFormKind::JoinPassword => true,
            ChannelFormKind::Create => self.loaded && !self.name.trim().is_empty(),
            ChannelFormKind::Edit => {
                self.loaded
                    && !self.name.trim().is_empty()
                    && (self.password_change != PasswordChange::Set || !self.password.is_empty())
            }
        }
    }
}

impl fmt::Debug for ChannelFormState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelFormState")
            .field("kind", &self.kind)
            .field("tab_id", &self.tab_id)
            .field("channel_id", &self.channel_id)
            .field("loaded", &self.loaded)
            .field("busy", &self.busy)
            .field("error", &self.error)
            .field("password", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}
