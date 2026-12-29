//! Complaints, roles-v1 administration, moderation, channel invites, and
//! ingress shield control (port of `client/admin.go`, `client/roles.go`,
//! `client/moderation.go`, `client/channel_invite.go`, and
//! `client/ingress_shield.go`).

use std::time::Duration;

use noxa_authorization::{ChannelAccessImpact, MemberPage, MemberQuery, RoleChange};
use noxa_netproto::{
    AccessCheck, AccessCheckResult, AuditLog, AuditLogResponse, BanList, BanListResponse,
    BanRemove, ChannelAccessPreview, ChannelIconSet, ChannelInviteRequest, ChannelInviteResult,
    ComplaintClear, ComplaintList, Complaints, IngressShieldStatus, KickClient, MSG_ACCESS_CHECK,
    MSG_ACCESS_CHECK_RESULT, MSG_AUDIT_LOG, MSG_AUDIT_LOG_RESPONSE, MSG_BAN_LIST,
    MSG_BAN_LIST_RESPONSE, MSG_CHANNEL_ACCESS_IMPACT, MSG_CHANNEL_ACCESS_PREVIEW,
    MSG_CHANNEL_INVITE_REQUEST, MSG_CHANNEL_INVITE_RESULT, MSG_COMPLAINT_CLEAR, MSG_COMPLAINT_LIST,
    MSG_COMPLAINTS, MSG_MEMBER_VOICE_SET, MSG_MEMBER_VOICE_STATE, MSG_ROLE_BAN_REMOVE,
    MSG_ROLE_BAN_REMOVED, MSG_ROLE_CHANGE, MSG_ROLE_CHANGE_RESULT, MSG_ROLE_CHANNEL_CHANGE,
    MSG_ROLE_CHANNEL_ICON_SAVED, MSG_ROLE_CHANNEL_ICON_SET, MSG_ROLE_CHANNEL_QUERY,
    MSG_ROLE_CHANNEL_RESULT, MSG_ROLE_CHANNEL_STATE, MSG_ROLE_MEMBER_QUERY, MSG_ROLE_MEMBERS,
    MSG_ROLE_QUERY, MSG_ROLE_STATE, MemberVoiceSet, MemberVoiceState, RoleBanRemoved,
    RoleChangeResult, RoleChannelChange, RoleChannelIconSaved, RoleChannelQuery, RoleChannelResult,
    RoleChannelState, RoleQuery, RoleState, decode, valid_invite_token,
};

use crate::runtime::ConnManager;
use crate::runtime::session_control::{ingress_shield, kick_client_acknowledged};

use super::App;

/// Validates a decoded [`ChannelInviteResult`] against the originating
/// [`ChannelInviteRequest`] (`ChannelInviteForTab` in `client/channel_invite.go`).
pub fn validate_channel_invite_result(
    request: &ChannelInviteRequest,
    result: &ChannelInviteResult,
) -> Result<(), String> {
    if result.action != request.action
        || result.channel_id != request.channel_id
        || (result.active && result.access != "guest" && result.access != "member")
        || (request.action == "regenerate"
            && (!result.active || !valid_invite_token(&result.token)))
        || (request.action != "regenerate" && !result.token.is_empty())
    {
        return Err("invalid channel invitation response".to_owned());
    }
    Ok(())
}

/// Sets a channel icon on a role-mode server and validates the echoed
/// `RoleChannelIconSaved.channel_id` (`setRoleChannelIcon`).
pub async fn set_role_channel_icon_on(
    cm: &ConnManager,
    channel_id: i64,
    data_base64: &str,
    copy_from_channel_id: i64,
) -> Result<RoleChannelIconSaved, String> {
    if channel_id < 1
        || copy_from_channel_id < 0
        || (copy_from_channel_id != 0 && !data_base64.is_empty())
    {
        return Err("invalid channel icon request".to_owned());
    }
    let req = ChannelIconSet {
        channel_id,
        data_base64: data_base64.to_owned(),
        copy_from_channel_id,
    };
    let frame = cm
        .request(
            MSG_ROLE_CHANNEL_ICON_SET,
            MSG_ROLE_CHANNEL_ICON_SAVED,
            &req,
            Duration::from_secs(15),
        )
        .await
        .map_err(|e| e.to_string())?;
    let result = decode::<RoleChannelIconSaved>(Some(&frame)).map_err(|e| e.to_string())?;
    if result.channel_id != channel_id {
        return Err("icon acknowledgement does not match the channel".to_owned());
    }
    Ok(result)
}

async fn complaint_list_on(cm: &ConnManager) -> Result<Complaints, String> {
    let frame = cm
        .request(
            MSG_COMPLAINT_LIST,
            MSG_COMPLAINTS,
            &ComplaintList,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<Complaints>(Some(&frame)).map_err(|e| e.to_string())
}

async fn complaint_clear_on(
    cm: &ConnManager,
    target_unique_id: &str,
    from_unique_id: &str,
) -> Result<Complaints, String> {
    let req = ComplaintClear {
        target_unique_id: target_unique_id.to_owned(),
        from_unique_id: from_unique_id.to_owned(),
    };
    let frame = cm
        .request(
            MSG_COMPLAINT_CLEAR,
            MSG_COMPLAINTS,
            &req,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<Complaints>(Some(&frame)).map_err(|e| e.to_string())
}

async fn audit_log_on(
    cm: &ConnManager,
    before_id: i64,
    limit: i64,
) -> Result<AuditLogResponse, String> {
    let req = AuditLog { before_id, limit };
    let frame = cm
        .request(
            MSG_AUDIT_LOG,
            MSG_AUDIT_LOG_RESPONSE,
            &req,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<AuditLogResponse>(Some(&frame)).map_err(|e| e.to_string())
}

async fn ban_list_on(cm: &ConnManager) -> Result<BanListResponse, String> {
    let frame = cm
        .request(
            MSG_BAN_LIST,
            MSG_BAN_LIST_RESPONSE,
            &BanList,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<BanListResponse>(Some(&frame)).map_err(|e| e.to_string())
}

async fn role_channel_state_on(
    cm: &ConnManager,
    query: &RoleChannelQuery,
) -> Result<RoleChannelState, String> {
    let frame = cm
        .request(
            MSG_ROLE_CHANNEL_QUERY,
            MSG_ROLE_CHANNEL_STATE,
            query,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<RoleChannelState>(Some(&frame)).map_err(|e| e.to_string())
}

async fn change_role_channel_on(
    cm: &ConnManager,
    change: &RoleChannelChange,
) -> Result<RoleChannelResult, String> {
    let frame = cm
        .request(
            MSG_ROLE_CHANNEL_CHANGE,
            MSG_ROLE_CHANNEL_RESULT,
            change,
            Duration::from_secs(35),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<RoleChannelResult>(Some(&frame)).map_err(|e| e.to_string())
}

async fn set_member_voice_on(
    cm: &ConnManager,
    change: &MemberVoiceSet,
) -> Result<MemberVoiceState, String> {
    let frame = cm
        .request(
            MSG_MEMBER_VOICE_SET,
            MSG_MEMBER_VOICE_STATE,
            change,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<MemberVoiceState>(Some(&frame)).map_err(|e| e.to_string())
}

async fn role_members_on(cm: &ConnManager, query: &MemberQuery) -> Result<MemberPage, String> {
    let payload = serde_json::to_vec(query).map_err(|e| e.to_string())?;
    let frame = cm
        .request_raw(
            MSG_ROLE_MEMBER_QUERY,
            MSG_ROLE_MEMBERS,
            payload,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    serde_json::from_slice::<MemberPage>(&frame.payload).map_err(|e| e.to_string())
}

async fn role_state_on(cm: &ConnManager, channel_id: i64) -> Result<RoleState, String> {
    let req = RoleQuery { channel_id };
    let frame = cm
        .request(
            MSG_ROLE_QUERY,
            MSG_ROLE_STATE,
            &req,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<RoleState>(Some(&frame)).map_err(|e| e.to_string())
}

async fn role_change_on(cm: &ConnManager, change: &RoleChange) -> Result<RoleChangeResult, String> {
    let frame = cm
        .request(
            MSG_ROLE_CHANGE,
            MSG_ROLE_CHANGE_RESULT,
            change,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<RoleChangeResult>(Some(&frame)).map_err(|e| e.to_string())
}

async fn check_access_on(
    cm: &ConnManager,
    query: &AccessCheck,
) -> Result<AccessCheckResult, String> {
    let frame = cm
        .request(
            MSG_ACCESS_CHECK,
            MSG_ACCESS_CHECK_RESULT,
            query,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<AccessCheckResult>(Some(&frame)).map_err(|e| e.to_string())
}

impl App {
    // --- Complaints (client/admin.go) ---

    /// Lists all filed complaints on the active tab (`ComplaintList`).
    pub async fn complaint_list(&self) -> Result<Complaints, String> {
        let cm = self.require_cm()?;
        complaint_list_on(&cm).await
    }

    /// Lists all filed complaints on `tab_id` (`ComplaintListForTab`).
    pub async fn complaint_list_for_tab(&self, tab_id: &str) -> Result<Complaints, String> {
        let cm = self.require_tab_cm(tab_id)?;
        complaint_list_on(&cm).await
    }

    /// Clears complaints against `target_unique_id` on the active tab (`ComplaintClear`).
    pub async fn complaint_clear(
        &self,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<Complaints, String> {
        let cm = self.require_cm()?;
        complaint_clear_on(&cm, target_unique_id, from_unique_id).await
    }

    /// Clears complaints against `target_unique_id` on `tab_id` (`ComplaintClearForTab`).
    pub async fn complaint_clear_for_tab(
        &self,
        tab_id: &str,
        target_unique_id: &str,
        from_unique_id: &str,
    ) -> Result<Complaints, String> {
        let cm = self.require_tab_cm(tab_id)?;
        complaint_clear_on(&cm, target_unique_id, from_unique_id).await
    }

    // --- Moderation (client/moderation.go) ---

    /// Fetches a page of the audit log on the active tab (`AuditLog`).
    pub async fn audit_log(&self, before_id: i64, limit: i64) -> Result<AuditLogResponse, String> {
        let cm = self.require_cm()?;
        audit_log_on(&cm, before_id, limit).await
    }

    /// Fetches a page of the audit log on `tab_id` (`AuditLogForTab`).
    pub async fn audit_log_for_tab(
        &self,
        tab_id: &str,
        before_id: i64,
        limit: i64,
    ) -> Result<AuditLogResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        audit_log_on(&cm, before_id, limit).await
    }

    /// Fetches the ban list on the active tab (`BanList`).
    pub async fn ban_list(&self) -> Result<BanListResponse, String> {
        let cm = self.require_cm()?;
        ban_list_on(&cm).await
    }

    /// Fetches the ban list on `tab_id` (`BanListForTab`).
    pub async fn ban_list_for_tab(&self, tab_id: &str) -> Result<BanListResponse, String> {
        let cm = self.require_tab_cm(tab_id)?;
        ban_list_on(&cm).await
    }

    /// Kicks or bans a client on the active tab (`KickClient`).
    pub async fn kick_client(
        &self,
        client_id: &str,
        from_server: bool,
        ban: bool,
        reason: &str,
        duration_seconds: i64,
    ) -> Result<(), String> {
        let cm = self.require_cm()?;
        kick_client_acknowledged(
            &cm,
            KickClient {
                client_id: client_id.to_owned(),
                from_server,
                ban,
                reason: reason.to_owned(),
                duration_seconds,
                ..Default::default()
            },
        )
        .await
    }

    /// Kicks or bans a client on `tab_id` (`KickClientForTab`).
    pub async fn kick_client_for_tab(
        &self,
        tab_id: &str,
        client_id: &str,
        from_server: bool,
        ban: bool,
        reason: &str,
        duration_seconds: i64,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        kick_client_acknowledged(
            &cm,
            KickClient {
                client_id: client_id.to_owned(),
                from_server,
                ban,
                reason: reason.to_owned(),
                duration_seconds,
                ..Default::default()
            },
        )
        .await
    }

    /// Disconnects a member from their current channel on a role-mode server
    /// (`DisconnectMemberForTab`).
    pub async fn disconnect_member_for_tab(
        &self,
        tab_id: &str,
        client_id: &str,
        expected_channel_id: i64,
        reason: &str,
    ) -> Result<(), String> {
        let cm = self.require_tab_cm(tab_id)?;
        if !cm.uses_role_authorization() {
            return Err("scoped member disconnect requires role authorization".to_owned());
        }
        if client_id.is_empty() || expected_channel_id <= 0 {
            return Err("choose a member's current channel before disconnecting".to_owned());
        }
        kick_client_acknowledged(
            &cm,
            KickClient {
                client_id: client_id.to_owned(),
                expected_channel_id,
                reason: reason.to_owned(),
                ..Default::default()
            },
        )
        .await
    }

    // --- Roles (client/roles.go) ---

    /// Sets a channel icon in role mode on `tab_id` (`SetRoleChannelIconForTab`).
    pub async fn set_role_channel_icon_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
        data_base64: &str,
        copy_from_channel_id: i64,
    ) -> Result<RoleChannelIconSaved, String> {
        let cm = self.require_tab_cm(tab_id)?;
        set_role_channel_icon_on(&cm, channel_id, data_base64, copy_from_channel_id).await
    }

    /// Removes a ban in role mode on `tab_id` and validates the echoed `ban_id`
    /// (`RemoveRoleBanForTab`).
    pub async fn remove_role_ban_for_tab(
        &self,
        tab_id: &str,
        ban_id: i64,
    ) -> Result<RoleBanRemoved, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let frame = cm
            .request(
                MSG_ROLE_BAN_REMOVE,
                MSG_ROLE_BAN_REMOVED,
                &BanRemove { ban_id },
                Duration::from_secs(15),
            )
            .await
            .map_err(|e| e.to_string())?;
        let result = decode::<RoleBanRemoved>(Some(&frame)).map_err(|e| e.to_string())?;
        if result.ban_id != ban_id {
            return Err("ban removal acknowledgement does not match the request".to_owned());
        }
        Ok(result)
    }

    /// Fetches role channel state on the active tab (`RoleChannelState`).
    pub async fn role_channel_state(
        &self,
        query: &RoleChannelQuery,
    ) -> Result<RoleChannelState, String> {
        let cm = self.require_cm()?;
        role_channel_state_on(&cm, query).await
    }

    /// Fetches role channel state on `tab_id` (`RoleChannelStateForTab`).
    pub async fn role_channel_state_for_tab(
        &self,
        tab_id: &str,
        query: &RoleChannelQuery,
    ) -> Result<RoleChannelState, String> {
        let cm = self.require_tab_cm(tab_id)?;
        role_channel_state_on(&cm, query).await
    }

    /// Commits a role channel tree/settings change on the active tab (`ChangeRoleChannel`).
    pub async fn change_role_channel(
        &self,
        change: &RoleChannelChange,
    ) -> Result<RoleChannelResult, String> {
        let cm = self.require_cm()?;
        change_role_channel_on(&cm, change).await
    }

    /// Commits a role channel tree/settings change on `tab_id` (`ChangeRoleChannelForTab`).
    pub async fn change_role_channel_for_tab(
        &self,
        tab_id: &str,
        change: &RoleChannelChange,
    ) -> Result<RoleChannelResult, String> {
        let cm = self.require_tab_cm(tab_id)?;
        change_role_channel_on(&cm, change).await
    }

    /// Updates member voice moderation state on the active tab (`SetMemberVoice`).
    pub async fn set_member_voice(
        &self,
        change: &MemberVoiceSet,
    ) -> Result<MemberVoiceState, String> {
        let cm = self.require_cm()?;
        set_member_voice_on(&cm, change).await
    }

    /// Updates member voice moderation state on `tab_id` (`SetMemberVoiceForTab`).
    pub async fn set_member_voice_for_tab(
        &self,
        tab_id: &str,
        change: &MemberVoiceSet,
    ) -> Result<MemberVoiceState, String> {
        let cm = self.require_tab_cm(tab_id)?;
        set_member_voice_on(&cm, change).await
    }

    /// Queries role members on the active tab (`RoleMembers`).
    pub async fn role_members(&self, query: &MemberQuery) -> Result<MemberPage, String> {
        let cm = self.require_cm()?;
        role_members_on(&cm, query).await
    }

    /// Queries role members on `tab_id` (`RoleMembersForTab`).
    pub async fn role_members_for_tab(
        &self,
        tab_id: &str,
        query: &MemberQuery,
    ) -> Result<MemberPage, String> {
        let cm = self.require_tab_cm(tab_id)?;
        role_members_on(&cm, query).await
    }

    /// Queries role state on the active tab (`RoleState`).
    pub async fn role_state(&self, channel_id: i64) -> Result<RoleState, String> {
        let cm = self.require_cm()?;
        role_state_on(&cm, channel_id).await
    }

    /// Queries role state on `tab_id` (`RoleStateForTab`).
    pub async fn role_state_for_tab(
        &self,
        tab_id: &str,
        channel_id: i64,
    ) -> Result<RoleState, String> {
        let cm = self.require_tab_cm(tab_id)?;
        role_state_on(&cm, channel_id).await
    }

    /// Commits a role policy change on the active tab (`RoleChange`).
    pub async fn role_change(&self, change: &RoleChange) -> Result<RoleChangeResult, String> {
        let cm = self.require_cm()?;
        role_change_on(&cm, change).await
    }

    /// Commits a role policy change on `tab_id` (`RoleChangeForTab`).
    pub async fn role_change_for_tab(
        &self,
        tab_id: &str,
        change: &RoleChange,
    ) -> Result<RoleChangeResult, String> {
        let cm = self.require_tab_cm(tab_id)?;
        role_change_on(&cm, change).await
    }

    /// Evaluates access on the active tab (`CheckAccess`).
    pub async fn check_access(&self, query: &AccessCheck) -> Result<AccessCheckResult, String> {
        let cm = self.require_cm()?;
        check_access_on(&cm, query).await
    }

    /// Evaluates access on `tab_id` (`CheckAccessForTab`).
    pub async fn check_access_for_tab(
        &self,
        tab_id: &str,
        query: &AccessCheck,
    ) -> Result<AccessCheckResult, String> {
        let cm = self.require_tab_cm(tab_id)?;
        check_access_on(&cm, query).await
    }

    /// Previews an unsaved channel policy impact without mutating server state
    /// (`PreviewChannelAccessForTab`).
    pub async fn preview_channel_access_for_tab(
        &self,
        tab_id: &str,
        query: &ChannelAccessPreview,
    ) -> Result<ChannelAccessImpact, String> {
        let cm = self.require_tab_cm(tab_id)?;
        let frame = cm
            .request(
                MSG_CHANNEL_ACCESS_PREVIEW,
                MSG_CHANNEL_ACCESS_IMPACT,
                query,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let response: ChannelAccessImpact =
            serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
        let (revision, mut channel_id) = if let Some(ref tree) = query.tree {
            (tree.expected_revision, tree.channel_id)
        } else {
            (
                query.change.expected_revision,
                query.change.channel.channel_id,
            )
        };
        if query.scope_channel_id != 0 {
            channel_id = query.scope_channel_id;
        }
        if response.revision != revision || response.channel_id != channel_id {
            return Err("access preview scope changed; refresh the editor".to_owned());
        }
        Ok(response)
    }

    // --- Channel Invites (client/channel_invite.go) ---

    /// Reads, regenerates, revokes, or resolves a channel invitation on `tab_id`
    /// (`ChannelInviteForTab`).
    pub async fn channel_invite_for_tab(
        &self,
        tab_id: &str,
        request: ChannelInviteRequest,
    ) -> Result<ChannelInviteResult, String> {
        if !request.valid() {
            return Err("invalid channel invitation".to_owned());
        }
        let cm = self.require_tab_cm(tab_id)?;
        let frame = cm
            .request(
                MSG_CHANNEL_INVITE_REQUEST,
                MSG_CHANNEL_INVITE_RESULT,
                &request,
                Duration::from_secs(10),
            )
            .await
            .map_err(|e| e.to_string())?;
        let result = decode::<ChannelInviteResult>(Some(&frame)).map_err(|e| e.to_string())?;
        validate_channel_invite_result(&request, &result)?;
        Ok(result)
    }

    // --- Ingress Shield (client/ingress_shield.go) ---

    /// Reads or overrides the displayed server's anti-raid ingress shield
    /// (`IngressShieldForTab`).
    pub async fn ingress_shield_for_tab(
        &self,
        tab_id: &str,
        override_mode: &str,
    ) -> Result<IngressShieldStatus, String> {
        let cm = self.require_tab_cm(tab_id)?;
        ingress_shield(&cm, override_mode).await
    }
}
