//! Session control operations: ingress shield, lobby privacy, runtime server
//! config, session info snapshot, and acknowledged membership mutations
//! (port of `client/ingress_shield.go`, `client/lobby_privacy.go`,
//! `client/serverconfig.go`, `client/session_info.go`, and `client/member_ack.go`).

use std::sync::Arc;
use std::time::Duration;

use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, BAN_UNCONFIRMED, ClientMoved, ClientRemoved, IngressShieldSet,
    IngressShieldStatus, JoinChannel, KickClient, MSG_CHANNEL_JOINED, MSG_CLIENT_MOVED,
    MSG_CLIENT_REMOVED, MSG_INGRESS_SHIELD, MSG_INGRESS_SHIELD_RESULT, MSG_JOIN_CHANNEL,
    MSG_KICK_CLIENT, MSG_MOVE_CLIENT, MSG_SERVER_CONFIG_QUERY, MSG_SERVER_CONFIG_RESPONSE,
    MSG_SERVER_CONFIG_SET, MSG_SET_STATUS, MSG_STATUS_SAVED, MessageType, MoveClient, ServerConfig,
    ServerConfigQuery, SetStatus, StatusSaved, decode,
};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use super::conn::{ConnManager, connection_security};

// --- ingress_shield.go ---

/// Reads the server's anti-raid shield, or forces it when `override_mode` is
/// `"on"`, `"off"`, or `"auto"` (`IngressShieldForTab`).
pub async fn ingress_shield(
    cm: &ConnManager,
    override_mode: &str,
) -> Result<IngressShieldStatus, String> {
    let request = IngressShieldSet {
        override_mode: override_mode.to_owned(),
    };
    if !override_mode.is_empty() && !request.valid() {
        return Err("override must be on, off or auto".to_owned());
    }
    if !cm.capabilities().shield {
        return Err("this server does not offer shield controls".to_owned());
    }
    let frame = cm
        .request(
            MSG_INGRESS_SHIELD,
            MSG_INGRESS_SHIELD_RESULT,
            &request,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<IngressShieldStatus>(Some(&frame)).map_err(|e| e.to_string())
}

/// Reports whether a frame payload represents a read-only shield status query
/// (`isShieldRead`), whose timeout may drain without tearing down the socket.
#[must_use]
pub fn is_shield_read(send: MessageType, payload: &[u8]) -> bool {
    if send != MSG_INGRESS_SHIELD {
        return false;
    }
    serde_json::from_slice::<serde_json::Value>(payload)
        .ok()
        .and_then(|v| {
            v.as_object().map(|obj| {
                obj.get("override")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .is_empty()
            })
        })
        .unwrap_or(false)
}

// --- lobby_privacy.go ---

/// Applies `hidden` to one live connection, preserving status/message and
/// updating local state only after an explicit matching `StatusSaved` reply
/// (`applyConnectionLobbyPrivacy`).
pub async fn apply_connection_lobby_privacy(cm: &ConnManager, hidden: bool) -> Result<(), String> {
    let _guard = cm.lobby_privacy_lock().await;
    let (connected, supported, applied, client_id, epoch) = cm.lobby_privacy_snapshot();
    if !connected || hidden == applied {
        return Ok(());
    }
    if !supported {
        return Err("lobby privacy saved, but this server must be upgraded to apply it".to_owned());
    }
    let req = SetStatus {
        ack_requested: true,
        privacy_only: true,
        hide_lobby_presence: Some(hidden),
        ..Default::default()
    };
    let frame = cm
        .request_on(
            epoch,
            MSG_SET_STATUS,
            MSG_STATUS_SAVED,
            &req,
            Duration::from_secs(10),
        )
        .await
        .map_err(|e| e.to_string())?;
    let reply = decode::<StatusSaved>(Some(&frame))
        .map_err(|_| "server did not confirm lobby privacy".to_owned())?;
    if reply.client_id != client_id || reply.hide_lobby_presence != Some(hidden) {
        return Err("server did not confirm lobby privacy".to_owned());
    }
    cm.mark_lobby_privacy_applied(epoch, &client_id, hidden);
    Ok(())
}

/// Applies `hidden` across multiple independent server connections concurrently
/// so one slow server does not stall the others (`applyLobbyPrivacyFor`).
pub async fn apply_lobby_privacy_many(
    managers: &[Arc<ConnManager>],
    hidden: bool,
) -> Result<(), Vec<String>> {
    let mut set = JoinSet::new();
    for (idx, cm) in managers.iter().enumerate() {
        let cm = Arc::clone(cm);
        set.spawn(async move { (idx, apply_connection_lobby_privacy(&cm, hidden).await) });
    }
    let mut ordered: Vec<Option<String>> = vec![None; managers.len()];
    while let Some(joined) = set.join_next().await {
        if let Ok((idx, Err(err))) = joined
            && idx < ordered.len()
        {
            ordered[idx] = Some(err);
        }
    }
    let errors: Vec<String> = ordered.into_iter().flatten().collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

// --- serverconfig.go ---

/// Queries runtime server settings (`getServerConfig`).
pub async fn get_server_config(cm: &ConnManager) -> Result<ServerConfig, String> {
    let frame = cm
        .request(
            MSG_SERVER_CONFIG_QUERY,
            MSG_SERVER_CONFIG_RESPONSE,
            &ServerConfigQuery,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ServerConfig>(Some(&frame)).map_err(|e| e.to_string())
}

/// Updates runtime server settings (`setServerConfig`).
pub async fn set_server_config(
    cm: &ConnManager,
    cfg: ServerConfig,
) -> Result<ServerConfig, String> {
    let frame = cm
        .request(
            MSG_SERVER_CONFIG_SET,
            MSG_SERVER_CONFIG_RESPONSE,
            &cfg,
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    decode::<ServerConfig>(Some(&frame)).map_err(|e| e.to_string())
}

// --- session_info.go ---

/// One connection's UI identity and transport status (`SessionInfo`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub mobile_account_key: String,
    pub mobile_available: bool,
    pub managed_relay: bool,
    pub authorization_model: String,
    pub client_id: String,
    pub nickname: String,
    pub is_guest: bool,
    pub connected: bool,
    pub security: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub update_recommended: String,
}

/// Captures one connection's session info atomically (`SessionInfoForTab`).
#[must_use]
pub fn session_info(cm: &ConnManager) -> SessionInfo {
    session_info_with_version(cm, &noxa_version::short())
}

/// Captures session info comparing against `current_version` (injectable for tests).
#[must_use]
pub fn session_info_with_version(cm: &ConnManager, current_version: &str) -> SessionInfo {
    let snap = cm.session_snapshot();
    if !snap.connected {
        return SessionInfo {
            is_guest: true,
            security: "offline".to_owned(),
            ..Default::default()
        };
    }
    let mobile_available = snap.supports_devices && snap.supports_web_login && !snap.is_guest;
    let mobile_account_key = if mobile_available {
        format!("{}|{}", snap.addr, snap.unique_id)
    } else {
        String::new()
    };
    SessionInfo {
        mobile_account_key,
        mobile_available,
        managed_relay: snap.managed_relay,
        authorization_model: snap.authorization_model,
        client_id: snap.client_id,
        nickname: snap.nickname,
        is_guest: snap.is_guest,
        connected: true,
        security: connection_security(snap.tls_used, &snap.fingerprint, snap.new_server),
        update_recommended: recommended_update(&snap.recommended_version, current_version),
    }
}

/// Returns `recommended` when `current` is a release older than `recommended`.
/// Dev builds and unparseable versions never update on a server's advice
/// (`recommendedUpdate`).
#[must_use]
pub fn recommended_update(recommended: &str, current: &str) -> String {
    if !noxa_version::is_release(current)
        || !noxa_version::is_release(recommended)
        || !noxa_version::compare(recommended, current)
    {
        return String::new();
    }
    recommended.to_owned()
}

// --- member_ack.go ---

#[derive(Deserialize)]
struct ExplicitChannelJoined {
    #[serde(default)]
    client_id: String,
    channel_id: Option<i64>,
}

/// Joins (or leaves when `channel_id == 0`) a channel, awaiting an explicit
/// `ChannelJoined` acknowledgement on role-mode servers (`joinChannelAcknowledged`).
pub async fn join_channel_acknowledged(
    cm: &ConnManager,
    mut msg: JoinChannel,
) -> Result<(), String> {
    msg.ack_requested = cm.uses_role_authorization();
    if !msg.ack_requested {
        return cm
            .write(MSG_JOIN_CHANNEL, &msg)
            .await
            .map_err(|e| e.to_string());
    }
    let client_id = cm.client_id_snapshot();
    if msg.channel_id < 0 || client_id.is_empty() {
        return Err("invalid membership request; refresh the session".to_owned());
    }
    let frame = cm
        .request(
            MSG_JOIN_CHANNEL,
            MSG_CHANNEL_JOINED,
            &msg,
            Duration::from_secs(20),
        )
        .await
        .map_err(|e| e.to_string())?;
    let joined: ExplicitChannelJoined =
        serde_json::from_slice(&frame.payload).map_err(|e| e.to_string())?;
    if joined.client_id != client_id || joined.channel_id != Some(msg.channel_id) {
        return Err(
            "membership acknowledgement does not match the request; refresh membership before retrying"
                .to_owned(),
        );
    }
    Ok(())
}

/// Moves a member to another channel, awaiting `ClientMoved` on role-mode
/// servers (`moveClientAcknowledged`).
pub async fn move_client_acknowledged(cm: &ConnManager, mut msg: MoveClient) -> Result<(), String> {
    msg.ack_requested = cm.uses_role_authorization();
    if !msg.ack_requested {
        return cm
            .write(MSG_MOVE_CLIENT, &msg)
            .await
            .map_err(|e| e.to_string());
    }
    let frame = cm
        .request(
            MSG_MOVE_CLIENT,
            MSG_CLIENT_MOVED,
            &msg,
            Duration::from_secs(20),
        )
        .await
        .map_err(|e| e.to_string())?;
    let moved = decode::<ClientMoved>(Some(&frame)).map_err(|e| e.to_string())?;
    if msg.client_id.is_empty()
        || msg.channel_id <= 0
        || moved.client_id != msg.client_id
        || moved.channel_id != msg.channel_id
    {
        return Err(
            "move acknowledgement does not match the request; refresh membership before retrying"
                .to_owned(),
        );
    }
    Ok(())
}

/// Disconnects, kicks, or bans a member, awaiting `ClientRemoved` on role-mode
/// servers (`kickClientAcknowledged`).
pub async fn kick_client_acknowledged(cm: &ConnManager, mut msg: KickClient) -> Result<(), String> {
    msg.ack_requested = cm.uses_role_authorization();
    if !msg.ack_requested {
        return cm
            .write(MSG_KICK_CLIENT, &msg)
            .await
            .map_err(|e| e.to_string());
    }
    if !msg.from_server && !msg.ban && msg.expected_channel_id <= 0 {
        return Err("choose a member's current channel before disconnecting".to_owned());
    }
    let frame = cm
        .request(
            MSG_KICK_CLIENT,
            MSG_CLIENT_REMOVED,
            &msg,
            Duration::from_secs(40),
        )
        .await
        .map_err(|e| e.to_string())?;
    let removed = decode::<ClientRemoved>(Some(&frame)).map_err(|e| e.to_string())?;
    if !removed.matches(&msg) {
        return Err(
            "removal acknowledgement does not match the request; refresh before retrying"
                .to_owned(),
        );
    }
    if removed.persistence == BAN_UNCONFIRMED {
        if removed.cleanup_pending {
            return Err(
                "sessions revoked; ban persistence is unconfirmed and resource cleanup is pending; refresh the ban list before retrying"
                    .to_owned(),
            );
        }
        return Err(
            "sessions revoked; ban persistence is unconfirmed; refresh the ban list before retrying"
                .to_owned(),
        );
    }
    if removed.cleanup_pending {
        if removed.ban {
            return Err("ban saved and sessions revoked; resource cleanup is pending".to_owned());
        }
        return Err("session revoked; resource cleanup is pending".to_owned());
    }
    Ok(())
}

/// Helper checking whether `authorization_model` uses role-based ACKs.
#[must_use]
pub fn is_role_authorization_model(model: &str) -> bool {
    model == AUTHORIZATION_MODEL_ROLES_V1
}
