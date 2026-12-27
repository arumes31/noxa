//! Role-authorized channel subscriptions (port of `internal/server/subscriptions.go`).

use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;
use std::time::Instant;

use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_netproto::{
    ChannelSubscribe, Frame, MSG_CHANNEL_KEY, MSG_SUBSCRIPTION_STATE, MessageType,
    SubscriptionState, decode,
};
use serde::Serialize;

use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE,
    GLOBAL_CHAT_SCOPE, ROLE_CHANNEL_DELIVERY, TcpServer, event_envelope,
};

/// Maximum channel IDs accepted in a single `ChannelSubscribe` request.
pub const MAX_SUBSCRIBE_TARGETS: usize = 64;

/// Maximum standing explicit channel subscriptions per client.
pub const MAX_SUBSCRIPTIONS: usize = 64;

#[derive(Serialize)]
struct RoleChannelEvent {
    channel_id: i64,
    payload: serde_json::Value,
}

impl TcpServer {
    /// Handles `MsgChannelSubscribe` — adds or removes explicit subscriptions
    /// and always replies with the authoritative full subscription set.
    pub async fn handle_channel_subscribe(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<ChannelSubscribe>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed channel_subscribe: {err}"),
                    )
                    .await;
            }
        };
        if msg.channel_ids.is_empty() || msg.channel_ids.len() > MAX_SUBSCRIBE_TARGETS {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("channel_ids count must be 1..{MAX_SUBSCRIBE_TARGETS}"),
                )
                .await;
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        if client.rules_blocked() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before subscribing to channel chat",
                )
                .await;
        }
        if !self.chat_rate.allow(&client.unique_id(), Instant::now()) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "chat rate limit exceeded \u{2014} slow down",
                )
                .await;
        }

        let cid = client.id();
        if !msg.subscribe {
            sm.unsubscribe(&cid, &msg.channel_ids);
            return self.send_subscription_state(client).await;
        }

        let Some((current_channel_id, e2e_public_key)) = sm.client_channel_state(&cid) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "state backend unavailable",
                )
                .await;
        };
        let Some(sealer) = self.deps.chat_key_sealer.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        };
        if !sealer.configured() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "chat key manager unavailable",
                )
                .await;
        }
        if e2e_public_key.is_empty() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "publish an encryption key before subscribing \u{2014} a subscriber that cannot be sealed to could not read the channel",
                )
                .await;
        }

        let mut held: HashSet<i64> = sm.subscriptions(&cid).into_iter().collect();
        let mut refused = false;
        for &target_id in &msg.channel_ids {
            let allowed = self
                .require_role_access(client, target_id, &Capability::VIEW_CHANNEL)
                .is_ok();
            if !allowed || target_id <= 0 || sm.get_channel(target_id).is_none() {
                refused = true;
                continue;
            }
            if target_id == current_channel_id || held.contains(&target_id) {
                continue;
            }
            if held.len() >= MAX_SUBSCRIPTIONS {
                refused = true;
                continue;
            }
            sm.subscribe(&cid, &[target_id]);
            if self.deliver_scope_key(client, target_id).await.is_err() {
                sm.unsubscribe(&cid, &[target_id]);
                refused = true;
                continue;
            }
            held.insert(target_id);
        }
        if refused {
            self.send_error_for(
                client,
                origin,
                ERR_CODE_PERMISSION_DENIED,
                "one or more channels are unavailable for subscription",
            )
            .await?;
        }
        self.send_subscription_state(client).await
    }

    /// Seals and sends the current scope key for `scope` to `client`.
    pub async fn deliver_scope_key(
        &self,
        client: &Client,
        scope: i64,
    ) -> Result<(), DispatchError> {
        if self.deps.authority.is_some()
            && self
                .require_role_access(client, scope, &Capability::VIEW_CHANNEL)
                .is_err()
        {
            return Err(DispatchError::Protocol("permission denied".into()));
        }
        let Some(sealer) = self.deps.chat_key_sealer.as_ref() else {
            return Err(DispatchError::Protocol(
                "chat key manager unavailable".into(),
            ));
        };
        if !sealer.configured() {
            return Err(DispatchError::Protocol(
                "chat key manager unavailable".into(),
            ));
        }
        let pub_key = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&client.id()))
            .map(|c| c.e2e_public_key)
            .filter(|k| !k.is_empty())
            .unwrap_or_else(|| client.x25519());
        if pub_key.is_empty() {
            return Ok(());
        }
        match sealer.seal_current_for(scope, &pub_key).await {
            Ok(Some(key)) => {
                if self.deps.authority.is_some() {
                    // Re-verify VIEW_CHANNEL under role_metadata_mu after the async
                    // seal operation so a revoked client cannot receive the key.
                    let _meta = self.role_metadata_mu.lock().await;
                    if client.session_revoked()
                        || self
                            .require_role_access(client, scope, &Capability::VIEW_CHANNEL)
                            .is_err()
                    {
                        return Err(DispatchError::Protocol("permission denied".into()));
                    }
                    self.write_metadata_reply(client, MSG_CHANNEL_KEY, &key)
                        .await
                } else {
                    self.write_message(client, MSG_CHANNEL_KEY, &key).await
                }
            }
            Ok(None) => Ok(()),
            Err(err) => Err(DispatchError::Protocol(err.to_string())),
        }
    }

    /// Returns the sorted authoritative subscription set for `client`:
    /// its explicit subscriptions plus the channel it currently stands in.
    #[must_use]
    pub fn subscription_set(&self, client: &Client) -> Vec<i64> {
        let Some(sm) = self.deps.state.as_ref() else {
            return Vec::new();
        };
        let cid = client.id();
        let mut seen = BTreeSet::new();
        if let Some((channel_id, _)) = sm.client_channel_state(&cid)
            && channel_id != 0
        {
            seen.insert(channel_id);
        }
        for id in sm.subscriptions(&cid) {
            seen.insert(id);
        }
        seen.into_iter().collect()
    }

    /// Pushes the authoritative role-filtered subscription set to `client`.
    pub async fn send_subscription_state(&self, client: &Client) -> Result<(), DispatchError> {
        let evaluator = match self.require_role_session(client) {
            Ok(e) => e,
            Err(AuthzError::Unavailable(_)) | Err(AuthzError::RoleForbidden) => {
                // When no role authority is wired in minimal tests, still send the set
                // if authority is absent; if authority is present and closed/revoked, fail.
                if self.deps.authority.is_some() {
                    return Err(DispatchError::Protocol("role session unavailable".into()));
                }
                let ids = self.subscription_set(client);
                return self
                    .write_message(
                        client,
                        MSG_SUBSCRIPTION_STATE,
                        &SubscriptionState { channel_ids: ids },
                    )
                    .await;
            }
            Err(err) => return Err(DispatchError::Protocol(err.to_string())),
        };
        self.send_role_subscription_state(client, &evaluator).await
    }

    async fn send_role_subscription_state(
        &self,
        client: &Client,
        evaluator: &RoleEvaluator,
    ) -> Result<(), DispatchError> {
        let user_id = client.user_id();
        let ids: Vec<i64> = self
            .subscription_set(client)
            .into_iter()
            .filter(|&id| {
                evaluator
                    .evaluate(user_id, id, &Capability::VIEW_CHANNEL)
                    .allowed
            })
            .collect();
        self.write_message(
            client,
            MSG_SUBSCRIPTION_STATE,
            &SubscriptionState { channel_ids: ids },
        )
        .await
    }

    /// Returns connected clients subscribed to `channel_id` (excluding current
    /// members), revoking and notifying any subscriber that lost `VIEW_CHANNEL`.
    pub async fn channel_subscribers(&self, channel_id: i64) -> Vec<Arc<Client>> {
        if channel_id == GLOBAL_CHAT_SCOPE {
            return Vec::new();
        }
        let Some(sm) = self.deps.state.as_ref() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let mut revoked = Vec::new();
        for sc in sm.channel_subscribers(channel_id) {
            if sc.channel_id == channel_id {
                continue;
            }
            let Some(client) = self.client_by_id(&sc.client_id) else {
                continue;
            };
            let allowed = self
                .require_role_access(&client, channel_id, &Capability::VIEW_CHANNEL)
                .is_ok();
            if allowed {
                out.push(client);
            } else {
                revoked.push(client);
            }
        }
        for c in revoked {
            sm.unsubscribe(&c.id(), &[channel_id]);
            let _ = self.send_subscription_state(&c).await;
        }
        out
    }

    /// Delivers a pre-wrapped event payload to a channel's members and
    /// subscribers via the role-guarded delivery envelope.
    pub fn broadcast_channel_scoped(&self, channel_id: i64, payload: &[u8]) {
        let (Some(bc), Some(sm)) = (self.deps.broadcast.as_ref(), self.deps.state.as_ref()) else {
            return;
        };
        let Ok(payload_val) = serde_json::from_slice::<serde_json::Value>(payload) else {
            return;
        };
        let Ok(guarded) = event_envelope(
            ROLE_CHANNEL_DELIVERY,
            &RoleChannelEvent {
                channel_id,
                payload: payload_val,
            },
        ) else {
            return;
        };
        let mut recipients = BTreeSet::new();
        if channel_id == 0 {
            for sc in sm.list_clients() {
                recipients.insert(sc.client_id);
            }
        } else {
            for sc in sm.channel_members(channel_id) {
                recipients.insert(sc.client_id);
            }
            for sc in sm.channel_subscribers(channel_id) {
                recipients.insert(sc.client_id);
            }
        }
        for id in recipients {
            if let Some(client) = self.client_by_id(&id)
                && self
                    .require_role_access(&client, channel_id, &Capability::VIEW_CHANNEL)
                    .is_ok()
            {
                let _ = bc.broadcast_to_client(&client.id(), &guarded);
            }
        }
    }

    /// Pushes updated subscription state to each named connected client.
    pub async fn push_subscription_state_to(&self, client_ids: &[String]) {
        for id in client_ids {
            if let Some(client) = self.client_by_id(id) {
                let _ = self.send_subscription_state(&client).await;
            }
        }
    }
}
