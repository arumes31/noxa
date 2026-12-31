//! Channel lifecycle, membership joins/moves, invitations, and channel access
//! impact preview (port of `handlers_channels.go`, `channel_invite.go`,
//! `channel_access_preview.go`, `role_member_move.go`, and `member_ack.go`).

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use noxa_auth::{ReserveOutcome, login_failure_scope, source_address_key, verify_password};
use noxa_authorization::{
    Background, Capability, Error as AuthzError, RoleEvaluator, preview_channel_access_in_scope,
    preview_channel_tree_in_scope,
};
use noxa_channels::DeleteResult;
use noxa_netproto::{
    ChannelAccessPreview, ChannelInviteRequest, ChannelJoined, ClientMoved, Frame, JoinChannel,
    MEDIA_E2EE_REASON_CHANNEL_FULL, MSG_CHANNEL_ACCESS_IMPACT, MSG_CHANNEL_INVITE_RESULT,
    MSG_CHANNEL_JOINED, MSG_CLIENT_MOVED, MessageType, MoveClient, REASON_SERVER_BUSY, decode,
};
use noxa_state::Channel as StateChannel;
use serde::Serialize;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::chat_keys::ChatKeyManager;
use crate::content_ext::ChatContentExtension;
use crate::hub::{
    Client, DispatchError, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, EVENT_CHANNEL_DELETED, EVENT_CHANNEL_UPDATED,
    EVENT_USER_MOVED, TcpServer, UserEvent,
};
use crate::shield::audit_with_detail;

/// Bounded concurrency for stopping recordings across deleted channel subtrees.
pub const MAX_CONCURRENT_DELETED_RECORDER_STOPS: usize = 8;

/// Bounded concurrency for key-rotation fan-out (`runReconcileFanout`).
const MAX_CONCURRENT_KEY_FANOUT: usize = 16;

/// Broadcast payload for `channel_deleted`.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelDeletedEvent {
    pub channel_id: i64,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub channel_ids: Vec<i64>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// Broadcast payload for `channel_updated`.
#[derive(Debug, Clone, Serialize)]
pub struct ChannelUpdatedEvent {
    pub recording: bool,
    pub channel_id: i64,
    pub topic: String,
    pub max_clients: i64,
    pub opus_bitrate: i64,
    pub opus_fec: bool,
    pub opus_dtx: bool,
    pub opus_stereo: bool,
    pub slow_mode_seconds: i64,
    pub description: String,
    pub order_index: i64,
    pub parent_id: i64,
}

/// Snapshots a channel's editable fields for `channel_updated`
/// (`channelUpdatedEventFor` in `handlers_channels.go`).
#[must_use]
pub fn channel_updated_event_for(ch: &StateChannel) -> ChannelUpdatedEvent {
    ChannelUpdatedEvent {
        recording: ch.recording,
        channel_id: ch.channel_id,
        topic: ch.topic.clone(),
        max_clients: ch.max_clients,
        opus_bitrate: ch.opus_bitrate,
        opus_fec: ch.opus_fec,
        opus_dtx: ch.opus_dtx,
        opus_stereo: ch.opus_stereo,
        slow_mode_seconds: ch.slow_mode_seconds,
        description: ch.description.clone(),
        order_index: ch.order_index,
        parent_id: ch.parent_id,
    }
}

impl ChatContentExtension {
    /// Publishes every side effect shared by explicit and automatic
    /// channel-subtree deletion (`ApplyChannelDeletion` in `handlers_channels.go`).
    pub async fn apply_channel_deletion(
        &self,
        server: &TcpServer,
        result: &DeleteResult,
        reason: &str,
    ) {
        if result.channel_ids.is_empty() {
            return;
        }
        // Revoke subtree file capabilities BEFORE broadcasting deletion so
        // the authorization boundary closes before visibility.
        if let Some(hooks) = self.extra_hooks.as_ref() {
            for &channel_id in &result.channel_ids {
                if let Err(err) = hooks.tombstone_channel_data(channel_id) {
                    tracing::warn!(
                        channel_id,
                        error = %err,
                        "tombstoning deleted channel files failed"
                    );
                }
            }
        }
        server.broadcast_event(
            EVENT_CHANNEL_DELETED,
            &ChannelDeletedEvent {
                channel_id: result.root_id,
                channel_ids: result.channel_ids.clone(),
                reason: reason.to_string(),
            },
        );
        if let Some(voice) = server.deps.voice.as_ref() {
            for member in &result.members {
                voice.leave_channel(&member.client_id, member.channel_id);
            }
        }
        for member in &result.members {
            server.park_media_seat_from(&member.client_id, member.channel_id);
        }
        server
            .push_subscription_state_to(&result.subscriber_ids)
            .await;

        // Stop deleted channel recordings with bounded parallelism.
        if let Some(recorder) = server.deps.recorder.as_ref() {
            let sem = Arc::new(tokio::sync::Semaphore::new(
                MAX_CONCURRENT_DELETED_RECORDER_STOPS,
            ));
            let mut handles = Vec::with_capacity(result.channel_ids.len());
            for &channel_id in &result.channel_ids {
                let rec = Arc::clone(recorder);
                let sem = Arc::clone(&sem);
                handles.push(tokio::spawn(async move {
                    let _permit = sem.acquire_owned().await;
                    let _ = tokio::task::spawn_blocking(move || {
                        if let Err(err) = rec.stop(channel_id) {
                            tracing::debug!(
                                channel_id,
                                error = %err,
                                "stopping deleted channel recording"
                            );
                        }
                    })
                    .await;
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        }

        // Forget cached chat keys and clean up deleted channel files/icons.
        for &channel_id in &result.channel_ids {
            if let Some(keys) = self.chat_keys.as_ref() {
                keys.forget_deleted_scope(channel_id).await;
            }
            if let Some(hooks) = self.extra_hooks.as_ref() {
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    hooks.delete_channel_data(channel_id),
                )
                .await;
            }
            if let Some(assets) = self.emoji_store.as_ref() {
                let assets = Arc::clone(assets);
                let icon_name = channel_id.to_string();
                let _ =
                    tokio::task::spawn_blocking(move || assets.remove_image("icons", &icon_name))
                        .await;
            }
        }
    }

    /// Broadcasts a channel's current editable fields (`BroadcastChannelUpdated`).
    pub fn broadcast_channel_updated(&self, server: &TcpServer, channel_id: i64) {
        let Some(sm) = server.deps.state.as_ref() else {
            return;
        };
        let Some(ch) = sm.get_channel(channel_id) else {
            return;
        };
        server.broadcast_event(EVENT_CHANNEL_UPDATED, &channel_updated_event_for(&ch));
    }

    /// Handles `MsgJoinChannel` (`handleJoinChannel` in `handlers_channels.go`).
    pub async fn handle_join_channel(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let mut msg = match decode::<JoinChannel>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed join_channel: {err}"),
                    )
                    .await;
            }
        };
        if msg.ack_requested && msg.channel_id < 0 {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid channel")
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
        let requested = msg.clone();
        if let Some(ch) = sm.get_channel(msg.channel_id)
            && ch.system_kind == "home"
        {
            msg.channel_id = 0;
        }

        // Channel 0 is the connected lobby: leaving requires no join permission.
        if msg.channel_id == 0 {
            let (rotated_scope, ack_res) = {
                let _policy = match server.lease_role_session(client).await {
                    Ok(lease) => lease,
                    Err(err) => return server.send_role_error(client, origin, err).await,
                };
                let _meta = server.role_metadata_mu.lock().await;
                let _action = client.lock_role_action().await;
                if let Err(err) = server.require_role_session(client) {
                    drop(_action);
                    drop(_meta);
                    return server.send_role_error(client, origin, err).await;
                }
                let rotated = match self.leave_own_channel_locked(server, client).await {
                    Ok(scope) => scope,
                    Err(err) => {
                        return server
                            .send_metadata_error_for(client, origin, ERR_CODE_UNAVAILABLE, &err)
                            .await;
                    }
                };
                let ack = self.acknowledge_join(server, client, &requested).await;
                (rotated, ack)
            };
            if let Some(scope) = rotated_scope {
                self.rotate_and_redistribute_scope_key(server, scope).await;
            }
            return ack_res;
        }

        // Pre-check CONNECT, channel existence, text_only, rules, and password requirement.
        let evaluator = match server.lease_role_session(client).await {
            Ok(lease) => lease.evaluator.clone(),
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        if !evaluator
            .evaluate(client.user_id(), msg.channel_id, &Capability::CONNECT)
            .allowed
        {
            return server
                .send_role_error(client, origin, AuthzError::RoleForbidden)
                .await;
        }
        let Some(ch) = sm.get_channel(msg.channel_id) else {
            return server
                .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                .await;
        };
        if ch.text_only {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    &noxa_state::Error::TextChannel.to_string(),
                )
                .await;
        }
        if client.rules_blocked() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "accept the server rules before joining a channel",
                )
                .await;
        }

        let already_in = sm
            .get_client(&client.id())
            .is_some_and(|c| c.channel_id == msg.channel_id);
        let bypass = already_in
            || evaluator
                .evaluate(
                    client.user_id(),
                    msg.channel_id,
                    &Capability::BYPASS_CHANNEL_PASSWORD,
                )
                .allowed;
        let password_hash = if bypass {
            String::new()
        } else {
            ch.password_hash.clone()
        };

        // Expensive password verification runs OUTSIDE role_metadata_mu.
        if !password_hash.is_empty() {
            let source = login_failure_scope(
                &format!("channel:{}", source_address_key(&client.remote_ip())),
                "",
            );
            let principal = login_failure_scope(
                "channel",
                &format!("{}:{}", client.unique_id(), msg.channel_id),
            );
            if server.verified_secrets.known(&password_hash, &msg.password) {
                match self
                    .channel_password_limiter
                    .reserve_signature(&[&source, &principal])
                {
                    Some(attempt) => attempt.cancel(),
                    None => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                "too many channel password attempts, try again later",
                            )
                            .await;
                    }
                }
            } else {
                match self
                    .channel_password_limiter
                    .reserve_password(&[&source, &principal])
                {
                    ReserveOutcome::Busy => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                REASON_SERVER_BUSY,
                            )
                            .await;
                    }
                    ReserveOutcome::Locked => {
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                "too many channel password attempts, try again later",
                            )
                            .await;
                    }
                    ReserveOutcome::Allowed(attempt) => {
                        let pw = msg.password.clone();
                        let hash = password_hash.clone();
                        let verified =
                            tokio::task::spawn_blocking(move || verify_password(&pw, &hash))
                                .await
                                .unwrap_or(Err(noxa_auth::Error::PasswordMismatch));
                        if verified.is_err() {
                            attempt.fail();
                            return server
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_PERMISSION_DENIED,
                                    "invalid channel password",
                                )
                                .await;
                        }
                        attempt.succeed(&[&principal]);
                        server
                            .verified_secrets
                            .remember(&password_hash, &msg.password);
                    }
                }
            }
        }

        // Re-check policy and commit under role_metadata_mu + client.lock_role_action().
        // The lease keeps a policy change out until the join is done.
        let (rotated_scope, ack_res) = {
            let _policy = match server.lease_role_session(client).await {
                Ok(lease) => lease,
                Err(err) => return server.send_role_error(client, origin, err).await,
            };
            let _meta = server.role_metadata_mu.lock().await;
            let _action = client.lock_role_action().await;
            let evaluator =
                match server.require_role_access(client, msg.channel_id, &Capability::CONNECT) {
                    Ok(e) => e,
                    Err(err) => {
                        drop(_action);
                        drop(_meta);
                        return server.send_role_error(client, origin, err).await;
                    }
                };

            if client.rules_blocked() {
                return server
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "accept the server rules before joining a channel",
                    )
                    .await;
            }
            let Some(ch) = sm.get_channel(msg.channel_id) else {
                return server
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_FOUND,
                        "channel not found",
                    )
                    .await;
            };
            if ch.text_only {
                return server
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        &noxa_state::Error::TextChannel.to_string(),
                    )
                    .await;
            }
            let already_in = sm
                .get_client(&client.id())
                .is_some_and(|c| c.channel_id == msg.channel_id);
            let bypass = already_in
                || evaluator
                    .evaluate(
                        client.user_id(),
                        msg.channel_id,
                        &Capability::BYPASS_CHANNEL_PASSWORD,
                    )
                    .allowed;
            if !ch.password_hash.is_empty() && !bypass && ch.password_hash != password_hash {
                return server
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "channel password changed, retry joining",
                    )
                    .await;
            }

            let rotated = match self
                .move_client_locked(
                    server,
                    &evaluator,
                    &client.id(),
                    msg.channel_id,
                    &client.id(),
                )
                .await
            {
                Ok(scope) => scope,
                Err(err) => {
                    let code = if err.contains(MEDIA_E2EE_REASON_CHANNEL_FULL) {
                        ERR_CODE_PERMISSION_DENIED
                    } else if err.contains("channel is full") {
                        ERR_CODE_CONFLICT
                    } else {
                        ERR_CODE_NOT_FOUND
                    };
                    return server
                        .send_metadata_error_for(client, origin, code, &err)
                        .await;
                }
            };
            let ack = self.acknowledge_join(server, client, &msg).await;
            (rotated, ack)
        };
        if let Some(scope) = rotated_scope {
            self.rotate_and_redistribute_scope_key(server, scope).await;
        }
        ack_res
    }

    /// Leaves the client's current channel to the lobby (`leaveOwnChannelInContext`).
    /// Caller must hold `role_metadata_mu` and `client.lock_role_action()`.
    /// Returns the previous channel ID when its scope key must be rotated AFTER
    /// releasing `role_metadata_mu`.
    pub(crate) async fn leave_own_channel_locked(
        &self,
        server: &TcpServer,
        client: &Client,
    ) -> Result<Option<i64>, String> {
        let Some(sm) = server.deps.state.as_ref() else {
            return Err("state backend unavailable".into());
        };
        let cid = client.id();
        let previous_channel_id = if let Some(channels) = server.deps.channels.as_ref() {
            match channels.leave_client(&cid).await {
                Ok(prev) => prev,
                Err(err) if err.to_string().contains("not in a channel") => return Ok(None),
                Err(err) => return Err(err.to_string()),
            }
        } else {
            let Some(snap) = sm.get_client(&cid) else {
                return Err(noxa_state::Error::ClientNotFound.to_string());
            };
            match sm.leave_channel(&cid) {
                Ok(()) => snap.channel_id,
                Err(noxa_state::Error::NotInChannel) => return Ok(None),
                Err(err) => return Err(err.to_string()),
            }
        };

        server
            .own_moves
            .remember_own_channel_move(&cid, previous_channel_id, 0, false);
        server.park_media_seat(&cid);
        sm.set_priority_speaker(&cid, false);
        sm.set_sharing(&cid, false);
        let rotated_scope = if previous_channel_id > 0 {
            if let Some(voice) = server.deps.voice.as_ref() {
                voice.leave_channel(&cid, previous_channel_id);
            }
            Some(previous_channel_id)
        } else {
            None
        };
        let _ = server.send_subscription_state(client).await;
        server.broadcast_event(
            EVENT_USER_MOVED,
            &UserEvent {
                client_id: cid.clone(),
                from_channel_id: previous_channel_id,
                channel_id: 0,
                by_client_id: cid,
                ..Default::default()
            },
        );
        Ok(rotated_scope)
    }

    /// Moves `client_id` to `channel_id` and performs post-move voice, key,
    /// subscription, and broadcast updates (`moveClientWithCause`).
    /// Returns the previous channel ID when its scope key must be rotated AFTER
    /// releasing `role_metadata_mu`.
    pub(crate) async fn move_client_locked(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        client_id: &str,
        channel_id: i64,
        moved_by: &str,
    ) -> Result<Option<i64>, String> {
        let Some(sm) = server.deps.state.as_ref() else {
            return Err("state backend unavailable".into());
        };
        let undo_seat = server
            .carry_media_seat(client_id, channel_id)
            .map_err(|e| e.to_string())?;
        let previous_channel_id = if let Some(channels) = server.deps.channels.as_ref() {
            match channels
                .move_client_within_capacity(client_id, channel_id)
                .await
            {
                Ok(prev) => prev,
                Err(err) => {
                    undo_seat.undo();
                    return Err(err.to_string());
                }
            }
        } else {
            let prev = sm.get_client(client_id).map_or(0, |c| c.channel_id);
            if let Err(err) = sm.move_client_within_capacity(client_id, channel_id) {
                undo_seat.undo();
                return Err(err.to_string());
            }
            prev
        };

        server.own_moves.remember_own_channel_move(
            client_id,
            previous_channel_id,
            channel_id,
            !moved_by.is_empty() && moved_by != client_id,
        );
        if previous_channel_id != channel_id {
            sm.set_sharing(client_id, false);
        }
        if let Some(member) = sm.get_client(client_id) {
            if !evaluator
                .evaluate(member.user_id, channel_id, &Capability::PRIORITY_SPEAKER)
                .allowed
            {
                sm.set_priority_speaker(client_id, false);
            }
            if !evaluator
                .evaluate(member.user_id, channel_id, &Capability::SHARE_SCREEN)
                .allowed
            {
                sm.set_sharing(client_id, false);
            }
        }
        if let Some(voice) = server.deps.voice.as_ref() {
            if previous_channel_id != 0 && previous_channel_id != channel_id {
                voice.leave_channel(client_id, previous_channel_id);
            }
            voice.join_channel(client_id, channel_id);
        }
        if channel_id > 0
            && let Some(ext) = server.deps.extension_dispatcher.as_ref()
            && let Some(arc_srv) = server.self_arc()
        {
            ext.on_channel_joined(&arc_srv, client_id);
        }
        let rotated_scope = if previous_channel_id > 0 && previous_channel_id != channel_id {
            Some(previous_channel_id)
        } else {
            None
        };
        if let Some(target_client) = server.client_by_id(client_id) {
            if let Err(err) = self
                .deliver_scope_key_locked(server, evaluator, &target_client, channel_id)
                .await
            {
                tracing::warn!(
                    client_id = %target_client.id(),
                    channel_id,
                    error = %err,
                    "delivering channel key after move failed"
                );
            }
            let _ = server.send_subscription_state(&target_client).await;
        }
        server.broadcast_event(
            EVENT_USER_MOVED,
            &UserEvent {
                client_id: client_id.to_string(),
                from_channel_id: previous_channel_id,
                channel_id,
                by_client_id: moved_by.to_string(),
                ..Default::default()
            },
        );
        Ok(rotated_scope)
    }

    /// Delivers `scope`'s current key while caller already holds `role_metadata_mu`
    /// (avoiding re-locking `role_metadata_mu` as `TcpServer::deliver_scope_key` would).
    pub(crate) async fn deliver_scope_key_locked(
        &self,
        server: &TcpServer,
        evaluator: &RoleEvaluator,
        client: &Client,
        scope: i64,
    ) -> Result<(), DispatchError> {
        if client.session_revoked()
            || !evaluator
                .evaluate(client.user_id(), scope, &Capability::VIEW_CHANNEL)
                .allowed
        {
            return Err(DispatchError::Protocol("permission denied".into()));
        }
        let pub_key = self.published_key(server, client);
        if pub_key.is_empty() {
            return Ok(());
        }
        let ck = if let Some(keys) = self.chat_keys.as_ref().filter(|k| k.configured()) {
            let (generation, _) = keys
                .ensure_scope(scope)
                .await
                .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            keys.seal_for(scope, generation, &pub_key)
                .await
                .map_err(|e| DispatchError::Protocol(e.to_string()))?
        } else if let Some(sealer) = server
            .deps
            .chat_key_sealer
            .as_ref()
            .filter(|s| s.configured())
        {
            match sealer.seal_current_for(scope, &pub_key).await {
                Ok(Some(ck)) => ck,
                Ok(None) => return Ok(()),
                Err(e) => return Err(DispatchError::Protocol(e.to_string())),
            }
        } else {
            return Ok(());
        };
        server
            .write_metadata_reply(client, noxa_netproto::MSG_CHANNEL_KEY, &ck)
            .await
    }

    /// Rotates `scope`'s key (coalescing leaves inside `chat_key_rotate_min_seconds`)
    /// and redistributes the new generation to remaining online members and entitled
    /// subscribers outside `role_metadata_mu` with bounded concurrency.
    pub async fn rotate_and_redistribute_scope_key(&self, server: &TcpServer, scope: i64) {
        if scope <= 0 {
            return;
        }
        let configured = self.chat_keys.as_ref().is_some_and(|k| k.configured())
            || server
                .deps
                .chat_key_sealer
                .as_ref()
                .is_some_and(|s| s.configured());
        if !configured {
            return;
        }

        let window_secs = {
            let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
            cfg.chat_key_rotate_min_secs
        };
        if window_secs > 0
            && let (Ok(handle), Some(srv_arc)) =
                (tokio::runtime::Handle::try_current(), server.upgrade_self())
        {
            {
                let mut pending = self.rot_pending.lock().unwrap_or_else(|e| e.into_inner());
                if !pending.insert(scope) {
                    // A timer is already armed for this scope; this leave rides along.
                    return;
                }
            }
            let pending_arc = Arc::clone(&self.rot_pending);
            let chat_keys = self.chat_keys.clone();
            let window = Duration::from_secs(window_secs as u64);
            let mut stop_rx = srv_arc.stop_tx.subscribe();
            handle.spawn(async move {
                let stopped = tokio::select! {
                    _ = tokio::time::sleep(window) => false,
                    _ = stop_rx.wait_for(|&s| s) => true,
                };
                {
                    let mut pending = pending_arc.lock().unwrap_or_else(|e| e.into_inner());
                    pending.remove(&scope);
                }
                if !stopped {
                    do_rotate_and_redistribute(&srv_arc, chat_keys.as_deref(), scope).await;
                }
            });
            return;
        }

        do_rotate_and_redistribute(server, self.chat_keys.as_deref(), scope).await;
    }

    async fn acknowledge_join(
        &self,
        server: &TcpServer,
        client: &Client,
        msg: &JoinChannel,
    ) -> Result<(), DispatchError> {
        if !msg.ack_requested {
            return Ok(());
        }
        server
            .write_metadata_reply(
                client,
                MSG_CHANNEL_JOINED,
                &ChannelJoined {
                    client_id: client.id(),
                    channel_id: msg.channel_id,
                },
            )
            .await
    }

    /// Handles `MsgMoveClient` (`handleMoveClient` + `moveRoleMember`).
    pub async fn handle_move_client(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let msg = match decode::<MoveClient>(Some(frame)) {
            Ok(m) => m,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed move_client: {err}"),
                    )
                    .await;
            }
        };

        let move_res: Result<Option<i64>, AuthzError> = async {
            let policy = server.lease_role_session(client).await?;
            let _meta = server.role_metadata_mu.lock().await;
            if client.session_revoked() || client.rules_blocked() {
                return Err(AuthzError::RoleForbidden);
            }
            self.move_role_member_locked(
                server,
                &policy.evaluator,
                client.user_id(),
                &client.unique_id(),
                &client.id(),
                &msg,
            )
            .await
        }
        .await;

        let rotated_scope = match move_res {
            Ok(scope) => scope,
            Err(err) => {
                if matches!(err, AuthzError::RoleConflict) {
                    return server
                        .send_error_for(client, origin, ERR_CODE_CONFLICT, "channel is full")
                        .await;
                }
                if let AuthzError::Unavailable(Some(ref detail)) = err
                    && detail.contains(MEDIA_E2EE_REASON_CHANNEL_FULL)
                {
                    return server
                        .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, detail)
                        .await;
                }
                return server.send_role_error(client, origin, err).await;
            }
        };
        if let Some(scope) = rotated_scope {
            self.rotate_and_redistribute_scope_key(server, scope).await;
        }
        if msg.ack_requested {
            return server
                .write_committed_reply(
                    client,
                    MSG_CLIENT_MOVED,
                    &ClientMoved {
                        client_id: msg.client_id,
                        channel_id: msg.channel_id,
                    },
                )
                .await;
        }
        Ok(())
    }

    async fn move_role_member_locked(
        &self,
        server: &TcpServer,
        e: &RoleEvaluator,
        actor_id: i64,
        actor_unique_id: &str,
        actor_client_id: &str,
        msg: &MoveClient,
    ) -> Result<Option<i64>, AuthzError> {
        if msg.client_id.is_empty() || msg.channel_id <= 0 {
            return Err(AuthzError::RoleInvalid(None));
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let destination = sm.get_channel(msg.channel_id);
        let is_home = destination
            .as_ref()
            .is_some_and(|ch| ch.system_kind == "home");
        if !e
            .evaluate(actor_id, msg.channel_id, &Capability::MOVE_MEMBERS)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        let Some(target) = server.client_by_id(&msg.client_id) else {
            return Err(AuthzError::RoleForbidden);
        };
        if !target.is_authed() {
            return Err(AuthzError::RoleForbidden);
        }
        let _target_action = target.lock_role_action().await;
        let Some(before) = sm.get_client(&target.id()) else {
            return Err(AuthzError::RoleForbidden);
        };
        if before.channel_id == 0
            || target.rules_blocked()
            || !e.can_move_member(actor_id, target.user_id())
            || !e
                .evaluate(actor_id, before.channel_id, &Capability::MOVE_MEMBERS)
                .allowed
            || (!is_home
                && !e
                    .evaluate(target.user_id(), msg.channel_id, &Capability::CONNECT)
                    .allowed)
            || (before.status == "invisible"
                && !e
                    .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed)
        {
            return Err(AuthzError::RoleForbidden);
        }
        if sm
            .get_channel(before.channel_id)
            .is_some_and(|src| src.system_kind == "home")
        {
            return Err(AuthzError::RoleForbidden);
        }
        if !is_home
            && let Some(dest) = destination.as_ref()
            && !dest.password_hash.is_empty()
            && !e
                .evaluate(
                    actor_id,
                    msg.channel_id,
                    &Capability::BYPASS_CHANNEL_PASSWORD,
                )
                .allowed
            && !e
                .evaluate(
                    target.user_id(),
                    msg.channel_id,
                    &Capability::BYPASS_CHANNEL_PASSWORD,
                )
                .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }

        if is_home {
            let rotated = self
                .leave_own_channel_locked(server, &target)
                .await
                .map_err(|msg| AuthzError::Unavailable(Some(msg)))?;
            if let Some(audit) = server.deps.audit.as_ref() {
                audit_with_detail(
                    audit,
                    actor_unique_id,
                    "member_moved",
                    &target.unique_id(),
                    &format!("channel={}->home", before.channel_id),
                    &[before.channel_id, msg.channel_id],
                )
                .await;
            }
            return Ok(rotated);
        }

        let rotated = match self
            .move_client_locked(server, e, &target.id(), msg.channel_id, actor_client_id)
            .await
        {
            Ok(scope) => scope,
            Err(err) => {
                if !err.contains(MEDIA_E2EE_REASON_CHANNEL_FULL) && err.contains("channel is full")
                {
                    return Err(AuthzError::RoleConflict);
                }
                return Err(AuthzError::Unavailable(Some(err)));
            }
        };
        if let Some(audit) = server.deps.audit.as_ref() {
            audit_with_detail(
                audit,
                actor_unique_id,
                "member_moved",
                &target.unique_id(),
                &format!("channel={}->{}", before.channel_id, msg.channel_id),
                &[before.channel_id, msg.channel_id],
            )
            .await;
        }
        Ok(rotated)
    }

    /// Handles `MsgChannelInviteRequest` (`handleChannelInvite` in `channel_invite.go`).
    pub async fn handle_channel_invite(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let req = match decode::<ChannelInviteRequest>(Some(frame)) {
            Ok(r) if r.valid() => r,
            _ => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid channel invitation",
                    )
                    .await;
            }
        };
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        let capability = match req.action.as_str() {
            "resolve" => Capability::CONNECT,
            "revoke" | "regenerate" => Capability::MANAGE_CHANNEL_ACCESS,
            _ => Capability::INVITE_OTHERS,
        };
        if !evaluator
            .evaluate(client.user_id(), req.channel_id, &capability)
            .allowed
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "channel invitation unavailable",
                )
                .await;
        }
        let Some(backend) = self.invite_store.as_ref() else {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "channel invitations require a server update",
                )
                .await;
        };

        let mut token = req.token.clone();
        if req.action == "regenerate" {
            let mut secret = Zeroizing::new([0u8; 32]);
            if let Err(err) = getrandom::fill(secret.as_mut()) {
                return Err(DispatchError::Protocol(format!(
                    "generating invite token: {err}"
                )));
            }
            token = URL_SAFE_NO_PAD.encode(secret.as_slice());
        }
        let hash = Sha256::digest(token.as_bytes());
        let mut out = match backend.channel_invite(&req, &hash).await {
            Ok(res) => res,
            Err(_) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "channel invitation unavailable",
                    )
                    .await;
            }
        };
        if req.action == "resolve"
            && ((out.access == "member" && client.user_id() <= 0) || !out.active)
        {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "this invitation requires an existing registered membership",
                )
                .await;
        }
        if req.action == "regenerate" {
            out.token = token;
        }
        if (req.action == "regenerate" || req.action == "revoke")
            && let Some(audit) = server.deps.audit.as_ref()
        {
            audit_with_detail(
                audit,
                &client.unique_id(),
                &format!("channel_invite_{}", req.action),
                &req.channel_id.to_string(),
                "",
                &[req.channel_id],
            )
            .await;
        }
        server
            .write_committed_reply(client, MSG_CHANNEL_INVITE_RESULT, &out)
            .await
    }

    /// Handles `MsgChannelAccessPreview` (`handleChannelAccessPreview` in
    /// `channel_access_preview.go`).
    pub async fn handle_channel_access_preview(
        &self,
        server: &TcpServer,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if server.deps.authority.is_none() {
            return server
                .send_role_error(client, origin, AuthzError::RolesNotConfigured)
                .await;
        }
        let query = match decode::<ChannelAccessPreview>(Some(frame)) {
            Ok(q) => q,
            Err(_) => {
                return server
                    .send_role_error(client, origin, AuthzError::RoleInvalid(None))
                    .await;
            }
        };
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => return server.send_role_error(client, origin, err).await,
        };
        let policy = evaluator.policy();
        let result = if let Some(tree) = query.tree {
            if !query.change.kind.as_str().is_empty() {
                return server
                    .send_role_error(client, origin, AuthzError::RoleInvalid(None))
                    .await;
            }
            preview_channel_tree_in_scope(
                &Background,
                policy,
                client.user_id(),
                tree,
                query.scope_channel_id,
                &query.user_ids,
            )
        } else {
            preview_channel_access_in_scope(
                &Background,
                policy,
                client.user_id(),
                query.change,
                query.scope_channel_id,
                &query.user_ids,
            )
        };
        match result {
            Ok(impact) => {
                let payload = serde_json::to_vec(&impact)
                    .map_err(|e| DispatchError::Protocol(e.to_string()))?;
                let out_frame = Frame::new(MSG_CHANNEL_ACCESS_IMPACT.raw(), payload);
                server
                    .write_frame_with_ceiling(client, &out_frame, crate::hub::ROLE_WRITE_CEILING)
                    .await
            }
            Err(err) => server.send_role_error(client, origin, err).await,
        }
    }
}

/// Performs one scope-key rotation and fans out the new generation to eligible
/// online members and subscribers with bounded concurrency, strictly outside
/// `role_metadata_mu`. Fails closed if `server.role_evaluator()` is unavailable.
async fn do_rotate_and_redistribute(
    server: &TcpServer,
    chat_keys: Option<&ChatKeyManager>,
    scope: i64,
) {
    // Skipping the rotation would leave the departed member a valid key.
    if let Some(authority) = server.deps.authority.as_ref() {
        let _ = authority.wait_for_policy_change().await;
    }
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        // Fail closed when the role policy snapshot is unavailable so keys are
        // never distributed without checking VIEW_CHANNEL.
        let evaluator = match server.role_evaluator() {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(
                    scope,
                    error = %err,
                    "chat key rotation authorization unavailable; skipping redistribution"
                );
                return;
            }
        };

        let new_gen = if let Some(keys) = chat_keys.filter(|k| k.configured()) {
            match keys.rotate(scope).await {
                Ok((generation, _)) => Some(generation),
                Err(err) => {
                    tracing::warn!(scope, error = %err, "rotating scope key failed");
                    return;
                }
            }
        } else if let Some(sealer) = server
            .deps
            .chat_key_sealer
            .as_ref()
            .filter(|s| s.configured())
        {
            sealer.rotate_scope_key(scope).await;
            None
        } else {
            return;
        };

        let Some(sm) = server.deps.state.as_ref() else {
            return;
        };
        let mut recipient_ids = std::collections::BTreeSet::new();
        for m in sm.channel_members(scope) {
            recipient_ids.insert(m.client_id);
        }
        for s in sm.channel_subscribers(scope) {
            recipient_ids.insert(s.client_id);
        }

        // Snapshot eligible recipients and pre-seal their channel key payloads
        // before spawning bounded concurrent writes.
        let mut deliveries = Vec::new();
        for cid in recipient_ids {
            let Some(c) = server.client_by_id(&cid) else {
                continue;
            };
            if c.session_revoked() || c.is_closed() {
                continue;
            }
            if !evaluator
                .evaluate(c.user_id(), scope, &Capability::VIEW_CHANNEL)
                .allowed
            {
                continue;
            }
            let pub_key = sm
                .get_client(&cid)
                .map(|sc| sc.e2e_public_key)
                .filter(|k| !k.is_empty())
                .unwrap_or_else(|| c.x25519());
            if pub_key.is_empty() {
                continue;
            }
            let ck = if let (Some(keys), Some(generation)) = (chat_keys, new_gen) {
                match keys.seal_for(scope, generation, &pub_key).await {
                    Ok(ck) => ck,
                    Err(err) => {
                        tracing::warn!(
                            client_id = %cid,
                            scope,
                            error = %err,
                            "sealing rotated scope key failed"
                        );
                        continue;
                    }
                }
            } else if let Some(sealer) = server.deps.chat_key_sealer.as_ref() {
                match sealer.seal_current_for(scope, &pub_key).await {
                    Ok(Some(ck)) => ck,
                    _ => continue,
                }
            } else {
                continue;
            };
            deliveries.push((c, ck));
        }

        if deliveries.is_empty() {
            return;
        }

        // Bounded concurrency fan-out matching Go's runReconcileFanout.
        // Re-verify fresh channel authorization under the client's role-action
        // lock right before delivering each sealed key so a policy revocation
        // or kick that completed during key rotation/sealing blocks delivery.
        if let Some(srv_arc) = server.upgrade_self() {
            let sem = Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_KEY_FANOUT));
            let mut handles = Vec::with_capacity(deliveries.len());
            for (c, ck) in deliveries {
                let srv = Arc::clone(&srv_arc);
                let sem = Arc::clone(&sem);
                handles.push(tokio::spawn(async move {
                    let Ok(_permit) = sem.acquire_owned().await else {
                        return;
                    };
                    let _action = c.lock_role_action().await;
                    if c.session_revoked() || c.is_closed() {
                        return;
                    }
                    let Ok(fresh_eval) = srv.role_evaluator() else {
                        return;
                    };
                    if !fresh_eval
                        .evaluate(c.user_id(), scope, &Capability::VIEW_CHANNEL)
                        .allowed
                    {
                        return;
                    }
                    if let Err(err) = srv
                        .write_metadata_reply(&c, noxa_netproto::MSG_CHANNEL_KEY, &ck)
                        .await
                    {
                        tracing::warn!(
                            client_id = %c.id(),
                            scope,
                            error = %err,
                            "delivering rotated key failed"
                        );
                    }
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        } else {
            for (c, ck) in deliveries {
                let _action = c.lock_role_action().await;
                if c.session_revoked() || c.is_closed() {
                    continue;
                }
                let Ok(fresh_eval) = server.role_evaluator() else {
                    continue;
                };
                if !fresh_eval
                    .evaluate(c.user_id(), scope, &Capability::VIEW_CHANNEL)
                    .allowed
                {
                    continue;
                }
                let _ = server
                    .write_metadata_reply(&c, noxa_netproto::MSG_CHANNEL_KEY, &ck)
                    .await;
            }
        }
    })
    .await;
}
