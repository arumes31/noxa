//! ServerQuery integration scope mapping and help text (port of
//! `commandScopes` in `role_bots.go` and `roleHelpText` in
//! `role_management.go`).

use noxa_auth::{
    IntegrationPrincipal, SCOPE_AUDIT_READ, SCOPE_CHANNELS_MANAGE, SCOPE_COMPLAINTS,
    SCOPE_DEVICES_MANAGE, SCOPE_MEMBERS_BAN, SCOPE_MEMBERS_KICK, SCOPE_MEMBERS_MOVE,
    SCOPE_MEMBERS_VOICE, SCOPE_MESSAGES_MANAGE, SCOPE_ROLES_MANAGE, SCOPE_ROLES_READ,
    SCOPE_SERVER_MANAGE, SCOPE_SERVER_READ,
};

/// Help text returned by the ServerQuery `help` command.
pub const ROLE_HELP_TEXT: &str = concat!(
    "authorization_model=roles-v1\n",
    "login <unique_id_or_nickname> <password> authorization_model=roles-v1\nlogout\nhelp\nversion\nquit\n",
    "SSH: set NOXA_AUTHORIZATION_MODEL=roles-v1 on each session channel before shell or exec.\n",
    "clientlist\nchannellist\nchannelinfo cid=<channel_id>\n",
    "rolelist [cid=<channel_id>]\nrolechange data=<escaped_JSON_with_expected_revision>\n",
    "rolemembers data=<escaped_JSON_with_expected_revision>\naccesscheck data=<escaped_JSON_with_expected_revision>\n",
    "channelquery data=<escaped_JSON>\nchannelchange data=<escaped_JSON_with_expected_revision>\n",
    "membervoice data=<escaped_JSON_with_client_id_and_channel_id>\n",
    "membermove data=<escaped_JSON_with_client_id_and_destination_channel_id>\n",
    "memberdisconnect data=<escaped_JSON_with_client_id_and_current_channel_id>\n",
    "memberkick data=<escaped_JSON_with_client_id>\nmemberban data=<escaped_JSON_with_client_id_and_duration_seconds>\n",
    "banquery data=<escaped_JSON_with_optional_before_id_and_limit>\n",
    "devicelist uid=<unique_id>\ndevicerevoke uid=<unique_id> did=<device_id>\ndevicereset uid=<unique_id> [keep=<device_id>]\n",
    "auditquery data=<escaped_JSON_with_optional_before_id_and_limit>\n",
    "complaintquery data=<escaped_JSON_with_optional_after_id_and_limit>\ncomplaintclear data=<escaped_JSON_with_target_unique_id>\n",
    "serverinfo\nclientinfo clid=<client_id>\nserverconfig\n",
    "medialimits\nmedialimitsset data=<escaped_complete_media_limits>\n",
    "rulesquery\n",
    "serverconfigset data=<escaped_complete_server_configuration>\n",
    "chatfilterquery\nchatfilterset data=<escaped_partial_chat_filters>\n",
    "servertextset data=<escaped_JSON_with_key_and_value>\n",
    "broadcast data=<escaped_JSON_with_text>\n",
    "ingressshield\ningressshieldset data=<escaped_JSON_with_override_on_off_or_auto>\n",
    "messagebulkdelete data=<escaped_JSON_with_channel_id_and_message_ids>\n",
    "integrationscopes data=<escaped_JSON_with_unique_id>\n",
    "integrationscopesset data=<escaped_JSON_with_unique_id_and_scopes_or_full>\n",
    "customquery data=<escaped_JSON_with_unique_id_and_optional_after_key_and_limit>\n",
    "customchange data=<escaped_JSON_with_unique_id_key_and_value_or_delete>\n",
    "Other protected commands are unavailable with roles-v1 authorization.\n",
);

/// Every protected ServerQuery command mapped to its required integration scope.
pub const COMMAND_SCOPES: &[(&str, &str)] = &[
    ("clientlist", SCOPE_SERVER_READ),
    ("channellist", SCOPE_SERVER_READ),
    ("channelinfo", SCOPE_SERVER_READ),
    ("channelquery", SCOPE_SERVER_READ),
    ("serverinfo", SCOPE_SERVER_READ),
    ("clientinfo", SCOPE_SERVER_READ),
    ("serverconfig", SCOPE_SERVER_READ),
    ("medialimits", SCOPE_SERVER_READ),
    ("rulesquery", SCOPE_SERVER_READ),
    ("chatfilterquery", SCOPE_SERVER_READ),
    ("customquery", SCOPE_SERVER_READ),
    ("serverconfigset", SCOPE_SERVER_MANAGE),
    ("medialimitsset", SCOPE_SERVER_MANAGE),
    ("chatfilterset", SCOPE_SERVER_MANAGE),
    ("servertextset", SCOPE_SERVER_MANAGE),
    ("broadcast", SCOPE_SERVER_MANAGE),
    ("ingressshield", SCOPE_SERVER_MANAGE),
    ("ingressshieldset", SCOPE_SERVER_MANAGE),
    ("customchange", SCOPE_SERVER_MANAGE),
    ("integrationscopes", SCOPE_SERVER_MANAGE),
    ("integrationscopesset", SCOPE_SERVER_MANAGE),
    ("rolelist", SCOPE_ROLES_READ),
    ("rolemembers", SCOPE_ROLES_READ),
    ("accesscheck", SCOPE_ROLES_READ),
    ("rolechange", SCOPE_ROLES_MANAGE),
    ("channelchange", SCOPE_CHANNELS_MANAGE),
    ("membervoice", SCOPE_MEMBERS_VOICE),
    ("membermove", SCOPE_MEMBERS_MOVE),
    ("memberdisconnect", SCOPE_MEMBERS_MOVE),
    ("memberkick", SCOPE_MEMBERS_KICK),
    ("memberban", SCOPE_MEMBERS_BAN),
    ("banquery", SCOPE_MEMBERS_BAN),
    ("devicelist", SCOPE_DEVICES_MANAGE),
    ("devicerevoke", SCOPE_DEVICES_MANAGE),
    ("devicereset", SCOPE_DEVICES_MANAGE),
    ("auditquery", SCOPE_AUDIT_READ),
    ("complaintquery", SCOPE_COMPLAINTS),
    ("complaintclear", SCOPE_COMPLAINTS),
    ("messagebulkdelete", SCOPE_MESSAGES_MANAGE),
];

/// Returns the integration scope required for a ServerQuery command name.
pub fn command_scope(name: &str) -> Option<&'static str> {
    COMMAND_SCOPES
        .iter()
        .find_map(|&(cmd, scope)| (cmd == name).then_some(scope))
}

/// Applies the integration principal's scope ceiling before parsing or effects.
pub fn command_allowed_by_scope(principal: &IntegrationPrincipal, name: &str) -> bool {
    let (_, scoped) = principal.scopes();
    if !scoped {
        return true;
    }
    command_scope(name).is_some_and(|scope| principal.allows_scope(scope))
}
