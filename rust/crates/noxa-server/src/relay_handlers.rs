//! Managed TURN relay credential issuance, authorization reconciliation, and
//! revocation handlers (port of `relay.go`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_netproto::{
    Frame, IceServer, MSG_RELAY_RESPONSE, MessageType, RelayRequest, RelayResponse, decode,
};
use tokio::sync::watch;

use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE,
    TcpServer,
};

/// Maximum idle time since a session's last control activity before relay
/// eligibility lapses (`relay.go`).
pub const RELAY_ACTIVITY_WINDOW: Duration = Duration::from_secs(45);

/// Per-actor cooldown between relay revocation requests (`relay.go`).
pub const RELAY_REVOKE_COOLDOWN: Duration = Duration::from_secs(1);

/// Interval for periodic background relay authorization reconciliation.
pub const RELAY_MAINTAIN_INTERVAL: Duration = Duration::from_secs(5);

/// Tracks per-client relay revocation cooldown timestamps.
#[derive(Debug, Default)]
pub struct RelayState {
    revoke_after: Mutex<HashMap<String, Instant>>,
}

impl RelayState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Removes per-client state on disconnect.
    pub fn remove_client(&self, client_id: &str) {
        self.revoke_after
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
    }

    fn allow_revoke(&self, client_id: &str, now: Instant) -> bool {
        let mut map = self.revoke_after.lock().unwrap_or_else(|e| e.into_inner());
        if map.get(client_id).is_some_and(|&after| now < after) {
            return false;
        }
        map.insert(client_id.to_string(), now + RELAY_REVOKE_COOLDOWN);
        true
    }
}

fn now_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64
}

/// Evaluates whether `client` is eligible for managed TURN relay access
/// (`relayAllowed` in `relay.go`). Guests, bots, rules-blocked, revoked, and
/// idle sessions are denied.
#[must_use]
pub fn relay_allowed(server: &TcpServer, evaluator: &RoleEvaluator, client: &Client) -> bool {
    if !client.is_authed()
        || client.session_revoked()
        || client.rules_blocked()
        || client.user_id() <= 0
    {
        return false;
    }
    if let Ok(elapsed) = client.last_activity().elapsed()
        && elapsed > RELAY_ACTIVITY_WINDOW
    {
        return false;
    }
    if client.is_bot() {
        return false;
    }
    if evaluator
        .evaluate(client.user_id(), 0, &Capability::CONNECT)
        .allowed
    {
        return true;
    }
    let Some(state) = server.deps.state.as_ref() else {
        return false;
    };
    for channel in state.list_channels() {
        if evaluator
            .evaluate(client.user_id(), channel.channel_id, &Capability::CONNECT)
            .allowed
            && evaluator
                .evaluate(
                    client.user_id(),
                    channel.channel_id,
                    &Capability::VIEW_CHANNEL,
                )
                .allowed
        {
            return true;
        }
    }
    false
}

/// Reconciles every connected state client's authorization lease on the
/// managed TURN relay (`reconcileRelay` in `relay.go`).
pub fn reconcile_relay(server: &TcpServer, evaluator: &RoleEvaluator) {
    let (Some(relay), Some(state)) = (server.deps.relay.as_ref(), server.deps.state.as_ref())
    else {
        return;
    };
    for member in state.list_clients() {
        let allowed = server
            .client_by_id(&member.client_id)
            .is_some_and(|client| relay_allowed(server, evaluator, &client));
        relay.authorize(&member.client_id, allowed);
    }
}

/// Periodically refreshes relay authorization leases until `stop_rx` fires
/// (`MaintainRelayAuthorization` in `relay.go`).
pub async fn maintain_relay_authorization(
    server: Arc<TcpServer>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut ticker = tokio::time::interval(RELAY_MAINTAIN_INTERVAL);
    ticker.tick().await;
    loop {
        tokio::select! {
            _ = stop_rx.wait_for(|&s| s) => return,
            _ = ticker.tick() => {
                if let Ok(evaluator) = server.role_evaluator() {
                    reconcile_relay(&server, &evaluator);
                }
            }
        }
    }
}

/// Handles `MsgRelayRequest` (`refresh` and `revoke`) (`handleRelay` in `relay.go`).
pub async fn handle_relay(
    server: &TcpServer,
    relay_state: &RelayState,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let request: RelayRequest = match decode(Some(frame)) {
        Ok(r) => r,
        Err(_) => {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid relay request")
                .await;
        }
    };
    let valid_action = request.action == "refresh" || request.action == "revoke";
    let invalid_refresh =
        request.action == "refresh" && (!request.session_id.is_empty() || request.all_sessions);
    if !valid_action || invalid_refresh {
        return server
            .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid relay request")
            .await;
    }
    let Some(relay) = server.deps.relay.as_ref() else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "managed relay unavailable",
            )
            .await;
    };
    if request.action == "revoke" {
        return revoke_relay(server, relay_state, client, origin, request).await;
    }
    let evaluator = match server.require_role_session(client) {
        Ok(e) => e,
        Err(err) => return server.send_role_error(client, origin, err).await,
    };
    let cid = client.id();
    relay.authorize(&cid, relay_allowed(server, &evaluator, client));
    let lease = match relay.issue(&cid) {
        Ok(l) => l,
        Err(_) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "relay access unavailable",
                )
                .await;
        }
    };
    let mut ice = server
        .deps
        .ice_servers
        .as_ref()
        .map_or_else(Vec::new, |f| f(&client.unique_id()));
    let turn_uris = server
        .cfg
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .turn
        .uris
        .clone();
    ice.push(IceServer {
        urls: turn_uris,
        username: lease.username,
        credential: lease.password,
    });
    server
        .write_message(
            client,
            MSG_RELAY_RESPONSE,
            &RelayResponse {
                action: "refresh".to_string(),
                session_id: cid,
                generation: lease.generation,
                server_time: now_unix_millis(),
                issued_at: lease.issued_at,
                refresh_at: lease.refresh_at,
                expires_at: lease.expires_at,
                ice_servers: ice,
            },
        )
        .await
}

async fn revoke_relay(
    server: &TcpServer,
    relay_state: &RelayState,
    actor: &Client,
    origin: MessageType,
    request: RelayRequest,
) -> Result<(), DispatchError> {
    if !relay_state.allow_revoke(&actor.id(), Instant::now()) {
        return server
            .send_error_for(
                actor,
                origin,
                ERR_CODE_MALFORMED,
                "relay revocation rate limit exceeded",
            )
            .await;
    }
    let Some(relay) = server.deps.relay.as_ref() else {
        return server
            .send_error_for(
                actor,
                origin,
                ERR_CODE_UNAVAILABLE,
                "managed relay unavailable",
            )
            .await;
    };

    let outcome: Result<(String, String, bool), AuthzError> = {
        let _meta = server.role_metadata_mu.lock().await;
        match server.require_role_session(actor) {
            Err(err) => Err(err),
            Ok(evaluator) => {
                let target_id = if request.session_id.is_empty() {
                    actor.id()
                } else {
                    request.session_id.clone()
                };
                match server.client_by_id(&target_id) {
                    None => Err(AuthzError::RoleForbidden),
                    Some(target) if !target.is_authed() => Err(AuthzError::RoleForbidden),
                    Some(target) => {
                        let permitted = if target.unique_id() != actor.unique_id() {
                            let can_kick = evaluator
                                .evaluate(actor.user_id(), 0, &Capability::KICK_MEMBERS)
                                .allowed;
                            let can_manage =
                                evaluator.can_manage_member(actor.user_id(), target.user_id());
                            let can_view_conn = evaluator
                                .evaluate(actor.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                                .allowed;
                            can_kick && can_manage && can_view_conn
                        } else {
                            true
                        };
                        if !permitted {
                            Err(AuthzError::RoleForbidden)
                        } else {
                            let target_unique_id = target.unique_id();
                            let mut changed = false;
                            if let Some(state) = server.deps.state.as_ref() {
                                for member in state.list_clients() {
                                    if member.client_id == target_id
                                        || (request.all_sessions
                                            && member.unique_id == target_unique_id)
                                    {
                                        changed = relay.revoke(&member.client_id) || changed;
                                    }
                                }
                            }
                            Ok((target_id, target_unique_id, changed))
                        }
                    }
                }
            }
        }
    };
    let (target_id, target_unique_id, changed) = match outcome {
        Ok(res) => res,
        Err(err) => return server.send_role_error(actor, origin, err).await,
    };

    if changed {
        let detail = format!("session={target_id}");
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            server.audit(
                &actor.unique_id(),
                "relay_revoked",
                &target_unique_id,
                &detail,
            ),
        )
        .await;
    }

    server
        .write_message(
            actor,
            MSG_RELAY_RESPONSE,
            &RelayResponse {
                action: "revoke".to_string(),
                session_id: target_id,
                server_time: now_unix_millis(),
                ..Default::default()
            },
        )
        .await
}
