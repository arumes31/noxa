//! Server moderation handlers — channel disconnect, server kick, persistent
//! ban (with guest IP banning and trusted-proxy filtering), server mute/deafen,
//! and rules-gate helpers (port of `handlers_moderation.go`, `handlers_rules.go`
//! extensions, `role_member_disconnect.go`, `role_ban.go`, and
//! `role_session_removal.go`).

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use noxa_auth::source_address_key;
use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_netproto::{
    BAN_SAVED, BAN_UNCONFIRMED, CONTROL_CLOSE_KICKED, ClientRemoved, Frame, KickClient,
    MAX_BAN_DURATION_SECONDS, MSG_CLIENT_REMOVED, MSG_MEMBER_VOICE_STATE, MemberDisconnectResult,
    MemberVoiceSet, MemberVoiceState, MessageType, decode,
};
use serde::Serialize;
use time::OffsetDateTime;

use crate::content_ext::ChatContentExtension;
use crate::content_store::ContentStoreError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_UNAVAILABLE, EVENT_KICKED, TcpServer,
};
use crate::shield::audit_with_detail;

/// Timeout for exclusive moderation persistence and session cleanup (`role_session_removal.go`).
const MODERATION_CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);

/// Broadcast event type for server-enforced mute/deafen changes.
pub const EVENT_MEMBER_VOICE_CHANGED: &str = "member_voice_changed";

/// Broadcast payload for `kicked` events (`kickEvent` in `handlers.go`).
#[derive(Debug, Clone, Default, Serialize)]
pub struct KickEvent {
    pub client_id: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub channel_id: i64,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub by_client_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(skip_serializing_if = "is_false")]
    pub from_server: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub ban: bool,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub expires_at: i64,
}

/// Wire-compatible broadcast payload matching `netproto.MemberVoiceState`.
#[derive(Debug, Clone, Serialize)]
struct MemberVoiceStateEvent<'a> {
    revision: i64,
    client_id: &'a str,
    channel_id: i64,
    muted: bool,
    deafened: bool,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Computes a temporary ban's expiry once so persistence and events never drift
/// (`banExpiration` in `handlers_moderation.go`). Returns `None` for permanent bans.
#[must_use]
pub fn ban_expiration(duration_seconds: i64) -> Option<OffsetDateTime> {
    if duration_seconds <= 0 {
        return None;
    }
    OffsetDateTime::now_utc().checked_add(time::Duration::seconds(duration_seconds))
}

/// Returns Unix milliseconds for `expires_at`, or `0` for permanent bans.
#[must_use]
pub fn ban_expiration_millis(expires_at: Option<OffsetDateTime>) -> i64 {
    match expires_at {
        Some(ts) => (ts.unix_timestamp_nanos() / 1_000_000) as i64,
        None => 0,
    }
}

/// Parses an IPv4/IPv6 CIDR prefix and reports whether `addr` falls inside it.
fn cidr_contains(cidr: &str, addr: IpAddr) -> bool {
    let Some((net_str, bits_str)) = cidr.split_once('/') else {
        return false;
    };
    let Ok(net_ip) = net_str.parse::<IpAddr>() else {
        return false;
    };
    let Ok(bits) = bits_str.parse::<u32>() else {
        return false;
    };
    match (net_ip.to_canonical(), addr.to_canonical()) {
        (IpAddr::V4(net), IpAddr::V4(ip)) if bits <= 32 => {
            if bits == 0 {
                true
            } else {
                let mask = !0u32 << (32 - bits);
                (net.to_bits() & mask) == (ip.to_bits() & mask)
            }
        }
        (IpAddr::V6(net), IpAddr::V6(ip)) if bits <= 128 => {
            if bits == 0 {
                true
            } else {
                let mask = !0u128 << (128 - bits);
                (net.to_bits() & mask) == (ip.to_bits() & mask)
            }
        }
        _ => false,
    }
}

/// Computes the canonical IP (or IPv6 /64) to IP-ban alongside a guest's ID ban
/// (`guestBanIP` in `handlers_moderation.go`). Returns `""` for registered
/// members and for web addresses that may be a reverse proxy.
#[must_use]
pub fn guest_ban_ip(server: &TcpServer, target: &Client) -> String {
    if target.user_id() != 0 {
        return String::new();
    }
    let Ok(raw_addr) = target.remote_ip().parse::<IpAddr>() else {
        return String::new();
    };
    let addr = raw_addr.to_canonical();
    if target.is_web_transport() {
        if addr.is_loopback() || addr.is_unspecified() {
            return String::new();
        }
        let proxies = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            cfg.web.trusted_proxies.clone()
        };
        for cidr in &proxies {
            if cidr_contains(cidr, addr) {
                return String::new();
            }
        }
    }
    source_address_key(&addr.to_string())
}

struct RoleBanResult {
    saved: bool,
    pending: bool,
    unique_id: String,
    expires_at: Option<OffsetDateTime>,
    rotated_scopes: Vec<i64>,
}

impl ChatContentExtension {
    /// Handles `MsgKickClient` (`handleKickClient` in `handlers_moderation.go`):
    /// channel disconnect, server kick, and persistent ban.
    pub async fn handle_kick_client(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<KickClient>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed kick_client: {err}"),
                    )
                    .await;
            }
        };
        if msg.expected_channel_id < 0
            || ((msg.from_server || msg.ban) && msg.expected_channel_id != 0)
            || (msg.ack_requested && !msg.from_server && !msg.ban && msg.expected_channel_id == 0)
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid channel-disconnect scope; refresh the member list",
                )
                .await;
        }

        // Pre-check capability before queuing on the exclusive moderation gate.
        if msg.ban || msg.from_server {
            let cap = if msg.ban {
                Capability::BAN_MEMBERS
            } else {
                Capability::KICK_MEMBERS
            };
            let allowed = server
                .require_role_access(client, 0, &cap)
                .is_ok_and(|_| !client.rules_blocked());
            if !allowed {
                let err = if server.deps.authority.is_none() {
                    AuthzError::Unavailable(None)
                } else {
                    AuthzError::RoleForbidden
                };
                return server.send_role_error(client, origin, err).await;
            }
        }

        if msg.ban {
            let (result, err) = {
                let _excl = self.exclusive_mod_mu.lock().await;
                let _meta = server.role_metadata_mu.lock().await;
                match server.require_role_session(client) {
                    Ok(e) if !client.rules_blocked() => {
                        self.ban_role_member_locked(
                            server,
                            &e,
                            client.user_id(),
                            &client.unique_id(),
                            &client.id(),
                            &msg.client_id,
                            &msg.reason,
                            msg.duration_seconds,
                        )
                        .await
                    }
                    Ok(_) => (
                        RoleBanResult {
                            saved: false,
                            pending: false,
                            unique_id: String::new(),
                            expires_at: None,
                            rotated_scopes: Vec::new(),
                        },
                        Err(AuthzError::RoleForbidden),
                    ),
                    Err(err) => (
                        RoleBanResult {
                            saved: false,
                            pending: false,
                            unique_id: String::new(),
                            expires_at: None,
                            rotated_scopes: Vec::new(),
                        },
                        Err(err),
                    ),
                }
            };
            for scope in result.rotated_scopes {
                self.rotate_and_redistribute_scope_key(server, scope).await;
            }
            if !result.unique_id.is_empty() && !result.saved {
                if msg.ack_requested {
                    return self
                        .acknowledge_removal(
                            server,
                            client,
                            &msg,
                            0,
                            BAN_UNCONFIRMED,
                            result.pending,
                        )
                        .await;
                }
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "ban persistence could not be confirmed; matching sessions were disconnected; refresh the ban list before retrying",
                    )
                    .await;
            }
            if let Err(err) = err {
                return server.send_role_error(client, origin, err).await;
            }
            if msg.ack_requested {
                return self
                    .acknowledge_removal(server, client, &msg, 0, BAN_SAVED, result.pending)
                    .await;
            }
            if result.pending {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "ban saved and sessions revoked; resource cleanup is pending",
                    )
                    .await;
            }
            return Ok(());
        }

        if msg.from_server {
            let kick_res = {
                let _excl = self.exclusive_mod_mu.lock().await;
                let _meta = server.role_metadata_mu.lock().await;
                match server.require_role_session(client) {
                    Ok(e) if !client.rules_blocked() => {
                        self.kick_role_member_locked(
                            server,
                            &e,
                            client.user_id(),
                            &client.unique_id(),
                            &client.id(),
                            &msg.client_id,
                            &msg.reason,
                        )
                        .await
                    }
                    Ok(_) => Err(AuthzError::RoleForbidden),
                    Err(err) => Err(err),
                }
            };
            let (pending, rotated_scope) = match kick_res {
                Ok(pair) => pair,
                Err(err) => return server.send_role_error(client, origin, err).await,
            };
            if let Some(scope) = rotated_scope {
                self.rotate_and_redistribute_scope_key(server, scope).await;
            }
            return self
                .acknowledge_removal(server, client, &msg, 0, "", pending)
                .await;
        }

        // Channel disconnect (!from_server && !ban).
        let disconnect_res = {
            let _meta = server.role_metadata_mu.lock().await;
            match server.require_role_session(client) {
                Ok(e) if !client.rules_blocked() => {
                    self.disconnect_role_member_locked(
                        server,
                        &e,
                        client.user_id(),
                        &client.unique_id(),
                        &client.id(),
                        &msg.client_id,
                        msg.expected_channel_id,
                        &msg.reason,
                    )
                    .await
                }
                Ok(_) => Err(AuthzError::RoleForbidden),
                Err(err) => Err(err),
            }
        };
        let (result, rotated_scope) = match disconnect_res {
            Ok(pair) => pair,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        if let Some(scope) = rotated_scope {
            self.rotate_and_redistribute_scope_key(server, scope).await;
        }
        self.acknowledge_removal(server, client, &msg, result.channel_id, "", false)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn disconnect_role_member_locked(
        &self,
        server: &TcpServer,
        e: &RoleEvaluator,
        actor_id: i64,
        actor_unique_id: &str,
        actor_client_id: &str,
        target_id: &str,
        expected_channel: i64,
        reason: &str,
    ) -> Result<(MemberDisconnectResult, Option<i64>), AuthzError> {
        if target_id.is_empty() || expected_channel < 0 || reason.len() > 4096 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let Some(target) = server.client_by_id(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _target_action = target.lock_role_action().await;
        let Some(before) = sm.get_client(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if before.channel_id <= 0
            || (expected_channel != 0 && before.channel_id != expected_channel)
            || !e.can_manage_member(actor_id, target.user_id())
            || !e
                .evaluate(actor_id, before.channel_id, &Capability::DISCONNECT_MEMBERS)
                .allowed
            || (before.status == "invisible"
                && !e
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return Err(AuthzError::RoleForbidden);
        }
        let rotated_scope = self
            .leave_own_channel_locked(server, &target)
            .await
            .map_err(|msg| AuthzError::Unavailable(Some(msg)))?;

        server.broadcast_event(
            EVENT_KICKED,
            &KickEvent {
                client_id: target_id.to_string(),
                channel_id: before.channel_id,
                by_client_id: actor_client_id.to_string(),
                reason: reason.to_string(),
                from_server: false,
                ban: false,
                expires_at: 0,
            },
        );
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_unique_id,
                "kick",
                &target.unique_id(),
                &format!("from_server=false duration_seconds=0 reason={reason}"),
                &[before.channel_id],
            )
            .await;
        }
        Ok((
            MemberDisconnectResult {
                client_id: target_id.to_string(),
                channel_id: before.channel_id,
            },
            rotated_scope,
        ))
    }

    #[allow(clippy::too_many_arguments)]
    async fn kick_role_member_locked(
        &self,
        server: &TcpServer,
        e: &RoleEvaluator,
        actor_id: i64,
        actor_unique_id: &str,
        actor_client_id: &str,
        target_id: &str,
        reason: &str,
    ) -> Result<(bool, Option<i64>), AuthzError> {
        if target_id.is_empty() || reason.len() > 4096 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        if !e.evaluate(actor_id, 0, &Capability::KICK_MEMBERS).allowed {
            return Err(AuthzError::RoleForbidden);
        }
        let Some(target) = server.client_by_id(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _target_action = target.lock_role_action().await;
        let Some(before) = sm.get_client(target_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !e.can_manage_member(actor_id, target.user_id())
            || !e
                .evaluate(actor_id, before.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
            || (before.status == "invisible"
                && !e
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return Err(AuthzError::RoleForbidden);
        }
        let event = KickEvent {
            client_id: target.id(),
            channel_id: before.channel_id,
            by_client_id: actor_client_id.to_string(),
            reason: reason.to_string(),
            from_server: true,
            ban: false,
            expires_at: 0,
        };
        let (pending, rotated_scope) = self
            .remove_role_session_locked(server, &target, &event)
            .await;
        if let Some(audit) = server.deps.audit.as_ref() {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                audit_with_detail(
                    audit,
                    actor_unique_id,
                    "kick",
                    &target.unique_id(),
                    &format!("from_server=true duration_seconds=0 reason={reason}"),
                    &[],
                ),
            )
            .await;
        }
        Ok((pending, rotated_scope))
    }

    #[allow(clippy::too_many_arguments)]
    async fn ban_role_member_locked(
        &self,
        server: &TcpServer,
        e: &RoleEvaluator,
        actor_id: i64,
        actor_unique_id: &str,
        actor_client_id: &str,
        target_id: &str,
        reason: &str,
        seconds: i64,
    ) -> (RoleBanResult, Result<(), AuthzError>) {
        let mut result = RoleBanResult {
            saved: false,
            pending: false,
            unique_id: String::new(),
            expires_at: None,
            rotated_scopes: Vec::new(),
        };
        if target_id.is_empty()
            || reason.len() > 4096
            || !(0..=MAX_BAN_DURATION_SECONDS).contains(&seconds)
        {
            return (result, Err(AuthzError::RoleInvalid(None)));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return (result, Err(AuthzError::Unavailable(None)));
        };
        if !e.evaluate(actor_id, 0, &Capability::BAN_MEMBERS).allowed {
            return (result, Err(AuthzError::RoleForbidden));
        }
        let Some(target) = server.client_by_id(target_id) else {
            return (result, Err(AuthzError::RoleForbidden));
        };
        if !target.is_authed() {
            return (result, Err(AuthzError::RoleForbidden));
        }
        let Some(before) = sm.get_client(target_id) else {
            return (result, Err(AuthzError::RoleForbidden));
        };
        if !e.can_manage_member(actor_id, target.user_id())
            || !e
                .evaluate(actor_id, before.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
            || (before.status == "invisible"
                && !e
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return (result, Err(AuthzError::RoleForbidden));
        }

        result.unique_id = target.unique_id();
        result.expires_at = ban_expiration(seconds);
        let banned_by = if actor_id > 0 { Some(actor_id) } else { None };
        let guest_ip = guest_ban_ip(server, &target);

        let insert_res = if let Some(ban_store) = self.ban_write_store.as_ref() {
            match tokio::time::timeout(
                MODERATION_CLEANUP_TIMEOUT,
                ban_store.insert_ban(
                    &result.unique_id,
                    &guest_ip,
                    reason,
                    banned_by,
                    result.expires_at,
                ),
            )
            .await
            {
                Ok(res) => res,
                Err(_) => Err(ContentStoreError::Unavailable(
                    "ban insert timed out".into(),
                )),
            }
        } else {
            Err(ContentStoreError::Unavailable(
                "ban store unavailable".into(),
            ))
        };
        result.saved = insert_res.is_ok();

        // Revoke every matching live session and parked resume tokens first.
        let sessions: Vec<Arc<Client>> = server
            .all_clients()
            .into_iter()
            .filter(|c| c.is_authed() && c.unique_id() == result.unique_id)
            .collect();
        for c in &sessions {
            c.revoke_session();
        }
        server.resume.revoke_account(&result.unique_id);

        for c in &sessions {
            let _action = c.lock_role_action().await;
            let channel_id = sm.client_channel_state(&c.id()).map_or(0, |(ch, _)| ch);
            let event = KickEvent {
                client_id: c.id(),
                channel_id,
                by_client_id: actor_client_id.to_string(),
                reason: reason.to_string(),
                from_server: true,
                ban: result.saved,
                expires_at: ban_expiration_millis(result.expires_at),
            };
            let (pending, rotated) = self.remove_role_session_locked(server, c, &event).await;
            result.pending = pending || result.pending;
            if let Some(scope) = rotated
                && !result.rotated_scopes.contains(&scope)
            {
                result.rotated_scopes.push(scope);
            }
        }

        if let Some(hooks) = self.extra_hooks.as_ref() {
            match tokio::time::timeout(
                MODERATION_CLEANUP_TIMEOUT,
                hooks.revoke_banned_recordings(&result.unique_id, target.user_id()),
            )
            .await
            {
                Ok(rec_pending) => {
                    result.pending = rec_pending || result.pending;
                }
                Err(_) => {
                    result.pending = true;
                }
            }
        } else if server.deps.recorder.is_some() {
            // Never report cleanup_pending=false when recordings are enabled on
            // the server but no recording-revocation hook is wired.
            result.pending = true;
        }

        let action = if result.saved {
            "ban"
        } else {
            "ban_unconfirmed"
        };
        if let Some(audit) = server.deps.audit.as_ref() {
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                audit_with_detail(
                    audit,
                    actor_unique_id,
                    action,
                    &result.unique_id,
                    &format!(
                        "duration_seconds={seconds} cleanup_pending={} reason={reason}",
                        result.pending
                    ),
                    &[],
                ),
            )
            .await;
        }
        let final_err = match insert_res {
            Ok(()) => Ok(()),
            Err(err) => Err(AuthzError::Unavailable(Some(err.to_string()))),
        };
        (result, final_err)
    }

    pub(crate) async fn remove_role_session_locked(
        &self,
        server: &TcpServer,
        target: &Arc<Client>,
        event: &KickEvent,
    ) -> (bool, Option<i64>) {
        let tid = target.id();
        target.mark_close_cause(CONTROL_CLOSE_KICKED);
        target.revoke_session();
        server.resume.revoke(target);
        if let Some(relay) = server.deps.relay.as_ref() {
            relay.revoke(&tid);
        }
        server.unregister_client(target);
        if let Some(hooks) = self.extra_hooks.as_ref() {
            hooks.disconnect_private_call(&tid);
        }
        if let Some(ft) = server.deps.file_transfer.as_ref() {
            ft.revoke_session_transfers(&tid);
        }
        let hidden = server
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&tid).map(|m| sm.presence_hidden(&m)))
            .unwrap_or(false);

        let removal_err = if let Some(channels) = server.deps.channels.as_ref() {
            match tokio::time::timeout(MODERATION_CLEANUP_TIMEOUT, channels.remove_client(&tid))
                .await
            {
                Ok(Ok(_)) => None,
                Ok(Err(err))
                    if err
                        .to_string()
                        .contains(&noxa_state::Error::ClientNotFound.to_string()) =>
                {
                    None
                }
                Ok(Err(err)) => Some(err.to_string()),
                Err(_) => Some("channel removal timed out".to_string()),
            }
        } else {
            if let Some(sm) = server.deps.state.as_ref() {
                sm.remove_client(&tid);
            }
            None
        };
        server.release_media_seat(&tid);
        let voice_err = server
            .deps
            .voice
            .as_ref()
            .and_then(|v| v.close_peer(&tid).err());
        let pending = removal_err.is_some() || voice_err.is_some();
        if !pending {
            target.mark_disconnect_cleaned();
        }
        if let Some(bc) = server.deps.broadcast.as_ref() {
            bc.unregister(&tid);
        }
        let _ = tokio::time::timeout(
            MODERATION_CLEANUP_TIMEOUT,
            server.send_terminal_event(target, EVENT_KICKED, event),
        )
        .await;
        target.close_connection();
        if hidden {
            server.broadcast_to_admins(EVENT_KICKED, event, &target.unique_id(), None);
        } else {
            server.broadcast_event(EVENT_KICKED, event);
        }
        let rotated_scope = if removal_err.is_none() && event.channel_id > 0 {
            Some(event.channel_id)
        } else {
            None
        };
        (pending, rotated_scope)
    }

    async fn acknowledge_removal(
        &self,
        server: &TcpServer,
        client: &Client,
        msg: &KickClient,
        channel_id: i64,
        persistence: &str,
        pending: bool,
    ) -> Result<(), DispatchError> {
        if !msg.ack_requested {
            return Ok(());
        }
        server
            .write_committed_reply(
                client,
                MSG_CLIENT_REMOVED,
                &ClientRemoved {
                    client_id: msg.client_id.clone(),
                    from_server: msg.from_server,
                    ban: msg.ban,
                    channel_id,
                    persistence: persistence.to_string(),
                    cleanup_pending: pending,
                },
            )
            .await
    }

    /// Handles `MsgMemberVoiceSet` (server mute / server deafen moderation).
    pub async fn handle_member_voice_set(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<MemberVoiceSet>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed member_voice_set: {err}"),
                    )
                    .await;
            }
        };
        if msg.client_id.is_empty()
            || msg.channel_id <= 0
            || (msg.muted.is_none() && msg.deafened.is_none())
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid member voice moderation request",
                )
                .await;
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };

        let voice_res: Result<MemberVoiceState, AuthzError> = async {
            let _meta = server.role_metadata_mu.lock().await;
            let evaluator =
                server.require_role_access(client, msg.channel_id, &Capability::VIEW_CHANNEL)?;
            if client.rules_blocked() {
                return Err(AuthzError::RoleForbidden);
            }
            let Some(target) = server.client_by_id(&msg.client_id) else {
                return Err(AuthzError::RoleForbidden);
            };
            if !target.is_authed() {
                return Err(AuthzError::RoleForbidden);
            }
            let _target_action = target.lock_role_action().await;
            let Some(before) = sm.get_client(&msg.client_id) else {
                return Err(AuthzError::RoleForbidden);
            };
            if before.channel_id != msg.channel_id
                || !evaluator.can_manage_member(client.user_id(), target.user_id())
                || (before.status == "invisible"
                    && !evaluator
                        .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed)
            {
                return Err(AuthzError::RoleForbidden);
            }
            if msg.muted.is_some()
                && !evaluator
                    .evaluate(client.user_id(), msg.channel_id, &Capability::MUTE_MEMBERS)
                    .allowed
            {
                return Err(AuthzError::RoleForbidden);
            }
            if msg.deafened.is_some()
                && !evaluator
                    .evaluate(
                        client.user_id(),
                        msg.channel_id,
                        &Capability::DEAFEN_MEMBERS,
                    )
                    .allowed
            {
                return Err(AuthzError::RoleForbidden);
            }
            let updated = sm
                .set_server_voice_state(&msg.client_id, msg.muted, msg.deafened)
                .map_err(|_| AuthzError::Unavailable(Some("member voice update failed".into())))?;
            let result = MemberVoiceState {
                revision: updated.voice_revision,
                client_id: updated.client_id,
                channel_id: updated.channel_id,
                muted: updated.server_muted,
                deafened: updated.server_deafened,
            };
            if let Some(audit) = server.deps.audit.as_ref() {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    audit_with_detail(
                        audit,
                        &client.unique_id(),
                        "member_voice_changed",
                        &target.unique_id(),
                        &format!(
                            "channel={} muted={}->{} deafened={}->{}",
                            result.channel_id,
                            before.server_muted,
                            result.muted,
                            before.server_deafened,
                            result.deafened
                        ),
                        &[result.channel_id],
                    ),
                )
                .await;
            }
            server.broadcast_event(
                EVENT_MEMBER_VOICE_CHANGED,
                &MemberVoiceStateEvent {
                    revision: result.revision,
                    client_id: &result.client_id,
                    channel_id: result.channel_id,
                    muted: result.muted,
                    deafened: result.deafened,
                },
            );
            Ok(result)
        }
        .await;

        match voice_res {
            Ok(result) => {
                server
                    .write_metadata_reply(client, MSG_MEMBER_VOICE_STATE, &result)
                    .await
            }
            Err(err) => server.send_role_error(client, origin, err).await,
        }
    }
}
