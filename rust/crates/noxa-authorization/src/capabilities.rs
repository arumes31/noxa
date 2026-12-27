//! The named privileges of the role model and what the permission editor
//! shows for each.

/// Declares a name that travels as text and may hold a value this version
/// does not know. Validation rejects such a value where it matters.
macro_rules! wire_name {
    ($(#[$doc:meta])* $name:ident { $($constant:ident = $text:literal),* $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub struct $name(std::borrow::Cow<'static, str>);

        impl $name {
            $(pub const $constant: Self = Self(std::borrow::Cow::Borrowed($text));)*

            /// Every value this version knows, with the name of its constant.
            pub const ALL: &'static [(&'static str, &'static str)] =
                &[$((stringify!($constant), $text)),*];

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(text: String) -> Self {
                Self(std::borrow::Cow::Owned(text))
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}
pub(crate) use wire_name;

wire_name! {
    /// A named privilege in the role authorization model.
    Capability {
        ADMINISTRATOR = "administrator",
        VIEW_CHANNEL = "view_channel",
        READ_HISTORY = "read_history",
        SEND_MESSAGES = "send_messages",
        MENTION_EVERYONE = "mention_everyone",
        MANAGE_MESSAGES = "manage_messages",
        BYPASS_SLOWMODE = "bypass_slowmode",
        CONNECT = "connect",
        SPEAK = "speak",
        SHARE_CAMERA = "share_camera",
        SHARE_SCREEN = "share_screen",
        WHISPER = "whisper",
        PRIORITY_SPEAKER = "priority_speaker",
        UPLOAD_FILES = "upload_files",
        DOWNLOAD_FILES = "download_files",
        MANAGE_FILES = "manage_files",
        MOVE_MEMBERS = "move_members",
        MUTE_MEMBERS = "mute_members",
        DEAFEN_MEMBERS = "deafen_members",
        DISCONNECT_MEMBERS = "disconnect_members",
        KICK_MEMBERS = "kick_members",
        BAN_MEMBERS = "ban_members",
        MANAGE_CHANNELS = "manage_channels",
        MANAGE_CHANNEL_ACCESS = "manage_channel_access",
        INVITE_OTHERS = "invite_others",
        CREATE_TEMPORARY_CHANNELS = "create_temporary_channels",
        BYPASS_CHANNEL_PASSWORD = "bypass_channel_password",
        MANAGE_ROLES = "manage_roles",
        MANAGE_SERVER = "manage_server",
        MANAGE_EMOJI = "manage_emoji",
        MANAGE_CHAT_FILTERS = "manage_chat_filters",
        VIEW_AUDIT_LOG = "view_audit_log",
        VIEW_CONNECTION_INFO = "view_connection_info",
        VIEW_REMOTE_ADDRESSES = "view_remote_addresses",
        RECORD_CHANNEL = "record_channel",
        UPLOAD_AVATAR = "upload_avatar",
        POKE_MEMBERS = "poke_members",
    }
}

/// Drives validation and the localized permission editor.
#[derive(Debug, serde::Serialize)]
pub struct CapabilityInfo {
    pub key: Capability,
    pub group: &'static str,
    #[serde(rename = "en")]
    pub english: &'static str,
    #[serde(rename = "de")]
    pub german: &'static str,
    pub channel: bool,
    /// Without these the capability is not granted either.
    #[serde(skip_serializing_if = "<[Capability]>::is_empty")]
    pub requires: &'static [Capability],
}

const fn info(
    key: Capability,
    group: &'static str,
    english: &'static str,
    german: &'static str,
    channel: bool,
    requires: &'static [Capability],
) -> CapabilityInfo {
    CapabilityInfo {
        key,
        group,
        english,
        german,
        channel,
        requires,
    }
}

use Capability as C;
const VIEW: &[Capability] = &[C::VIEW_CHANNEL];
const SEND: &[Capability] = &[C::SEND_MESSAGES];
const CONNECT: &[Capability] = &[C::CONNECT];
const SPEAK: &[Capability] = &[C::SPEAK];

#[rustfmt::skip]
static CATALOG: [CapabilityInfo; 37] = [
    info(C::ADMINISTRATOR, "server", "Administrator", "Administrator", false, &[]),
    info(C::VIEW_CHANNEL, "access", "View channel", "Kanal sehen", true, &[]),
    info(C::READ_HISTORY, "text", "Read message history", "Nachrichtenverlauf lesen", true, VIEW),
    info(C::SEND_MESSAGES, "text", "Send messages", "Nachrichten senden", true, VIEW),
    info(C::MENTION_EVERYONE, "text", "Mention everyone", "Alle erwähnen", true, SEND),
    info(C::MANAGE_MESSAGES, "text", "Manage messages", "Nachrichten verwalten", true, VIEW),
    info(C::BYPASS_SLOWMODE, "text", "Bypass slowmode", "Langsamen Modus umgehen", true, SEND),
    info(C::CONNECT, "voice", "Connect to voice", "Sprachkanal betreten", true, VIEW),
    info(C::SPEAK, "voice", "Speak", "Sprechen", true, CONNECT),
    info(C::SHARE_CAMERA, "voice", "Share camera", "Kamera teilen", true, CONNECT),
    info(C::SHARE_SCREEN, "voice", "Share screen", "Bildschirm teilen", true, CONNECT),
    info(C::WHISPER, "voice", "Whisper", "Flüstern", true, SPEAK),
    info(C::PRIORITY_SPEAKER, "voice", "Priority speaker", "Vorrangiger Sprecher", true, SPEAK),
    info(C::UPLOAD_FILES, "files", "Upload files", "Dateien hochladen", true, VIEW),
    info(C::DOWNLOAD_FILES, "files", "Download files", "Dateien herunterladen", true, VIEW),
    info(C::MANAGE_FILES, "files", "Manage others' files", "Dateien anderer verwalten", true, VIEW),
    info(C::MOVE_MEMBERS, "moderation", "Move members", "Mitglieder verschieben", true, VIEW),
    info(C::MUTE_MEMBERS, "moderation", "Mute members", "Mitglieder stummschalten", true, VIEW),
    info(C::DEAFEN_MEMBERS, "moderation", "Deafen members", "Mitglieder gehörlos schalten", true, VIEW),
    info(C::DISCONNECT_MEMBERS, "moderation", "Disconnect members from voice", "Mitglieder aus Sprachkanal entfernen", true, VIEW),
    info(C::KICK_MEMBERS, "moderation", "Kick members from server", "Mitglieder vom Server entfernen", false, &[]),
    info(C::BAN_MEMBERS, "moderation", "Ban members", "Mitglieder sperren", false, &[]),
    info(C::MANAGE_CHANNELS, "access", "Manage channels", "Kanäle verwalten", true, VIEW),
    info(C::INVITE_OTHERS, "access", "Invite others", "Andere einladen", true, VIEW),
    info(C::MANAGE_CHANNEL_ACCESS, "access", "Manage channel access", "Kanalzugriff verwalten", true, VIEW),
    info(C::CREATE_TEMPORARY_CHANNELS, "access", "Create temporary channels", "Temporäre Kanäle erstellen", true, VIEW),
    info(C::BYPASS_CHANNEL_PASSWORD, "access", "Bypass channel password", "Kanalpasswort umgehen", true, VIEW),
    info(C::MANAGE_ROLES, "server", "Manage roles", "Rollen verwalten", false, &[]),
    info(C::MANAGE_SERVER, "server", "Manage server", "Server verwalten", false, &[]),
    info(C::MANAGE_EMOJI, "server", "Manage emoji", "Emoji verwalten", false, &[]),
    info(C::MANAGE_CHAT_FILTERS, "server", "Manage chat filters", "Chatfilter verwalten", false, &[]),
    info(C::VIEW_AUDIT_LOG, "server", "View audit log", "Prüfprotokoll ansehen", false, &[]),
    info(C::VIEW_CONNECTION_INFO, "server", "View connection statistics and invisible members", "Verbindungsstatistik und unsichtbare Mitglieder ansehen", false, &[]),
    info(C::VIEW_REMOTE_ADDRESSES, "server", "View remote addresses", "Remote-Adressen ansehen", false, &[]),
    info(C::RECORD_CHANNEL, "voice", "Record channel", "Kanal aufnehmen", true, CONNECT),
    info(C::UPLOAD_AVATAR, "profile", "Upload avatar", "Avatar hochladen", false, &[]),
    info(C::POKE_MEMBERS, "profile", "Poke members", "Mitglieder anstupsen", false, &[]),
];

/// Every capability in the order the editor shows them.
pub fn capabilities() -> &'static [CapabilityInfo] {
    &CATALOG
}

pub(crate) fn capability_info(key: &Capability) -> Option<&'static CapabilityInfo> {
    CATALOG.iter().find(|info| info.key == *key)
}

/// The capabilities a channel override may name, in editor order.
pub(crate) fn channel_capabilities() -> impl Iterator<Item = &'static Capability> {
    CATALOG
        .iter()
        .filter(|info| info.channel)
        .map(|info| &info.key)
}
