//! Role policy reconciliation across relay, file transfers, channels, media,
//! chat keys/subscriptions, real-time media packet guard, and own-channel-move
//! snapshot tracking (ports `role_reconcile.go`, `role_channels.go`,
//! `role_chat_reconcile.go`, `role_media_reconcile.go`, `role_media.go`,
//! `role_own_channel_move.go`, and `relay.go` authorization helpers).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use noxa_authorization::{
    Capability, Error as AuthzError, RoleEvaluator, RolePolicy, revoked_read_scopes,
};
use noxa_broadcast::{ChannelNode, OwnChannelMove, TreeSnapshot};
use noxa_channels::{ChannelManager, DeleteResult};
use noxa_netproto::{
    Frame, MSG_CHANNEL_KEY, MSG_SNAPSHOT, MSG_SUBSCRIPTION_STATE, SubscriptionState,
};
use noxa_webrtc::{MediaDelivery, SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO};
use sha2::{Digest, Sha256};

use crate::chat_keys::ChatKeyError;
use crate::hub::{Client, METADATA_WRITE_CEILING, TcpServer};
use crate::role_admin_ext::RolesAdminExtension;
use crate::role_channel_api::{file_capability, role_transfer_client};

/// Concurrency cap for reconciliation fan-out (`reconcileFanoutWorkers` in
/// `role_chat_reconcile.go`).
pub const RECONCILE_FANOUT_WORKERS: usize = 16;

/// Idle threshold beyond which a session loses TURN relay authorization
/// (`relayAllowed` in `relay.go`).
pub const RELAY_ACTIVITY_WINDOW: Duration = Duration::from_secs(45);

/// Channel tree reconciliation backend (`roleChannelReconciler` in `role_channels.go`).
#[async_trait]
pub trait RoleChannelReconciler: Send + Sync {
    async fn reconcile_role_channels(
        &self,
        policy: &RolePolicy,
        before_remove: Box<dyn FnMut(DeleteResult) -> Result<(), String> + Send>,
    ) -> Result<(), AuthzError>;
}

/// Production [`RoleChannelReconciler`] wrapping `Arc<noxa_channels::ChannelManager>`.
pub struct ChannelManagerReconciler {
    inner: Arc<ChannelManager>,
}

impl ChannelManagerReconciler {
    #[must_use]
    pub fn new(inner: Arc<ChannelManager>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl RoleChannelReconciler for ChannelManagerReconciler {
    async fn reconcile_role_channels(
        &self,
        policy: &RolePolicy,
        mut before_remove: Box<dyn FnMut(DeleteResult) -> Result<(), String> + Send>,
    ) -> Result<(), AuthzError> {
        self.inner
            .reconcile_role_channels(
                policy,
                Some(move |deleted: DeleteResult| {
                    before_remove(deleted).map_err(noxa_channels::Error::Callback)
                }),
            )
            .await
            .map_err(|e| match e {
                noxa_channels::Error::Authorization(auth) => auth,
                other => AuthzError::Unavailable(Some(other.to_string())),
            })
    }
}

/// Sibling-wave media/voice/icon/call hooks invoked during role reconciliation
/// and session teardown (plugged by Wave 6D / Wave 6E-2).
pub trait ReconcileMediaHooks: Send + Sync {
    fn set_whisper(&self, _client_id: &str, _clients: &[&str], _channels: &[i64], _active: bool) {}
    fn revoke_video(&self, _client_id: &str, _slot: &str) {}
    fn refresh_subscriber(&self, _client_id: &str) {}
    fn refresh_publishers(&self, _after: &RoleEvaluator) {}
    fn park_media_seat(&self, _client_id: &str) {}
    fn park_media_seat_from(&self, _client_id: &str, _channel_id: i64) {}
    fn release_media_seat(&self, _client_id: &str) {}
    fn forget_voice_connecting(&self, _client_id: &str) {}
    fn disconnect_private_call(&self, _client_id: &str) {}
    fn remove_channel_icon(&self, _channel_id: i64) -> Result<(), String> {
        Ok(())
    }
    fn stop_recording(&self, _channel_id: i64) -> Option<Result<(), String>> {
        None
    }
}

/// One recording as its owner started it. The number tells it apart from a
/// later recording of the same channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OwnedRecording {
    pub(crate) channel_id: i64,
    pub(crate) owner_user_id: i64,
    number: u64,
}

#[derive(Debug, Default)]
struct RecordingOwnershipInner {
    owners: HashMap<i64, OwnedRecording>,
    revoked: HashSet<i64>,
    started: u64,
}

/// Tracks recording initiating owners and revoked recordings across
/// `guard_role_media`, `ban_role_member`, and `reconcile_role_media`.
/// Both maps share one mutex so owner lookup and revocation marking are atomic.
#[derive(Debug, Default)]
pub struct RecordingOwnershipTracker {
    inner: Mutex<RecordingOwnershipInner>,
    /// Held while a recording starts or stops.
    lifecycle: Arc<tokio::sync::Mutex<()>>,
}

impl RecordingOwnershipTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Whoever starts or stops a recording holds this lock.
    #[must_use]
    pub fn lifecycle(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.lifecycle
    }

    pub fn set_owner(&self, channel_id: i64, owner_user_id: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.revoked.remove(&channel_id);
        inner.started += 1;
        let recording = OwnedRecording {
            channel_id,
            owner_user_id,
            number: inner.started,
        };
        inner.owners.insert(channel_id, recording);
    }

    #[must_use]
    pub fn owner(&self, channel_id: i64) -> Option<i64> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .get(&channel_id)
            .map(|recording| recording.owner_user_id)
    }

    #[must_use]
    pub fn is_revoked(&self, channel_id: i64) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revoked
            .contains(&channel_id)
    }

    /// Atomically marks every recording initiated by `owner_user_id` as revoked
    /// and returns the affected channel IDs.
    #[must_use]
    pub fn revoke_for_owner(&self, owner_user_id: i64) -> Vec<i64> {
        self.revoke_recordings_of(owner_user_id)
            .into_iter()
            .map(|recording| recording.channel_id)
            .collect()
    }

    fn revoke_recordings_of(&self, owner_user_id: i64) -> Vec<OwnedRecording> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let recordings: Vec<OwnedRecording> = inner
            .owners
            .values()
            .filter(|recording| recording.owner_user_id == owner_user_id)
            .copied()
            .collect();
        for recording in &recordings {
            inner.revoked.insert(recording.channel_id);
        }
        recordings
    }

    /// Snapshots all owned recordings for reconciliation.
    #[must_use]
    pub(crate) fn snapshot(&self) -> Vec<OwnedRecording> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .values()
            .copied()
            .collect()
    }

    pub fn mark_revoked(&self, channel_id: i64) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .revoked
            .insert(channel_id);
    }

    /// Marks `recording` as revoked. False when it is over, even if somebody
    /// records the channel again.
    pub(crate) fn revoke(&self, recording: OwnedRecording) -> bool {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let current = inner.owners.get(&recording.channel_id) == Some(&recording);
        if current {
            inner.revoked.insert(recording.channel_id);
        }
        current
    }

    pub fn clear_channel(&self, channel_id: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.owners.remove(&channel_id);
        inner.revoked.remove(&channel_id);
    }

    /// Stops every recording `owner_user_id` started and reports whether any
    /// stop is still pending. A recording that could not be stopped stays
    /// revoked, so the media guard delivers nothing more to it.
    pub async fn stop_for_owner(
        &self,
        server: &TcpServer,
        hooks: Option<&Arc<dyn ReconcileMediaHooks>>,
        owner_user_id: i64,
    ) -> bool {
        if owner_user_id <= 0 {
            return false;
        }
        let recordings = self.revoke_recordings_of(owner_user_id);
        self.stop_revoked(server, hooks, recordings).await.is_err()
    }

    /// Stops these recordings side by side, all within 10 s, and forgets their
    /// owners. A recording that ended meanwhile is left out, so nobody else's
    /// new recording in that channel is touched.
    async fn stop_revoked(
        &self,
        server: &TcpServer,
        hooks: Option<&Arc<dyn ReconcileMediaHooks>>,
        recordings: Vec<OwnedRecording>,
    ) -> Result<(), String> {
        if recordings.is_empty() {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        for &recording in &recordings {
            self.revoke(recording);
        }
        let lifecycle = Arc::clone(&self.lifecycle).lock_owned();
        let Ok(lifecycle) = tokio::time::timeout_at(deadline, lifecycle).await else {
            tracing::warn!("revoked recordings could not be stopped: another one is starting");
            return Err("recording stop timed out".to_string());
        };
        // Every stop keeps the lock, also one that outlives the limit.
        let lifecycle = Arc::new(lifecycle);
        let stops: Vec<_> = recordings
            .into_iter()
            .filter(|&recording| self.revoke(recording))
            .map(|recording| {
                let channel_id = recording.channel_id;
                let hooks = hooks.cloned();
                let recorder = server.deps.recorder.clone();
                let lifecycle = Arc::clone(&lifecycle);
                // Stopping waits for ffmpeg to finish its files.
                let stop = tokio::task::spawn_blocking(move || {
                    let _lifecycle = lifecycle;
                    hooks
                        .and_then(|h| h.stop_recording(channel_id))
                        .unwrap_or_else(|| match recorder {
                            Some(rec) => rec.stop(channel_id).map_err(|e| e.to_string()),
                            None => Err("recorder unavailable".to_string()),
                        })
                });
                (channel_id, stop)
            })
            .collect();
        let mut result = Ok(());
        for (channel_id, stop) in stops {
            let stopped = match tokio::time::timeout_at(deadline, stop).await {
                Ok(Ok(res)) => res,
                Ok(Err(err)) => Err(format!("recording stop task failed: {err}")),
                Err(_) => Err("recording stop timed out".to_string()),
            };
            if let Err(err) = stopped {
                let lower = err.to_ascii_lowercase();
                if !["not recording", "not being recorded", "not found"]
                    .iter()
                    .any(|s| lower.contains(s))
                {
                    tracing::warn!(channel_id, error = %err, "revoked recording could not be stopped");
                    result = Err(err);
                    continue;
                }
            }
            self.clear_channel(channel_id);
        }
        result
    }
}

/// Tracks each client's most recent channel transition so structural snapshots
/// carry `OwnChannelMove` without leaking it to bystanders
/// (`role_own_channel_move.go`).
#[derive(Debug, Default)]
pub struct OwnChannelMoveTracker {
    moves: RwLock<HashMap<String, OwnChannelMove>>,
}

impl OwnChannelMoveTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remember_own_channel_move(&self, client_id: &str, from: i64, to: i64, forced: bool) {
        if from == to {
            return;
        }
        self.moves
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                client_id.to_string(),
                OwnChannelMove {
                    channel_id: to,
                    forced,
                },
            );
    }

    #[must_use]
    pub fn last_move(&self, client_id: &str) -> Option<OwnChannelMove> {
        self.moves
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(client_id)
            .copied()
    }

    pub fn forget(&self, client_id: &str) {
        self.moves
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
    }

    /// Attaches `own_channel_move` to `snapshot` when `client` is currently in
    /// the recorded destination channel and can still see it
    /// (`decorateOwnChannelMove` in `role_own_channel_move.go`).
    pub fn decorate_own_channel_move(
        &self,
        server: &TcpServer,
        snapshot: &mut TreeSnapshot,
        client: &Client,
        evaluator: &RoleEvaluator,
    ) {
        let cid = client.id();
        let Some(mv) = self.last_move(&cid) else {
            return;
        };
        if mv.channel_id <= 0
            || !evaluator
                .evaluate(client.user_id(), mv.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
        {
            return;
        }
        let Some(sm) = server.deps.state.as_ref() else {
            return;
        };
        let Some(member) = sm.get_client(&cid) else {
            return;
        };
        if member.channel_id != mv.channel_id {
            return;
        }
        fn contains_self(nodes: &[ChannelNode], client_id: &str, channel_id: i64) -> bool {
            for node in nodes {
                if node
                    .clients
                    .iter()
                    .any(|m| m.client_id == client_id && m.channel_id == channel_id)
                {
                    return true;
                }
                if contains_self(&node.children, client_id, channel_id) {
                    return true;
                }
            }
            false
        }
        if contains_self(&snapshot.root_channels, &cid, mv.channel_id) {
            snapshot.own_channel_move = Some(mv);
        }
    }
}

/// Computes the recipient-visible SHA-256 digest of a snapshot ignoring
/// `generated_at` (`snapshotDigest` in `role_own_channel_move.go`).
#[must_use]
pub fn compute_snapshot_digest(snapshot: &TreeSnapshot) -> Option<[u8; 32]> {
    let mut copy = snapshot.clone();
    copy.generated_at = None;
    let raw = serde_json::to_vec(&copy).ok()?;
    Some(Sha256::digest(&raw).into())
}

/// Reports whether `client` is allowed to use the managed TURN relay under
/// `evaluator` (`relayAllowed` in `relay.go`). Guests, bots, revoked/rules-
/// blocked, and idle sessions never receive relay access.
#[must_use]
pub fn relay_allowed(server: &TcpServer, evaluator: &RoleEvaluator, client: &Client) -> bool {
    if !client.is_authed()
        || client.session_revoked()
        || client.rules_blocked()
        || client.user_id() <= 0
        || client.is_bot()
    {
        return false;
    }
    if SystemTime::now()
        .duration_since(client.last_activity())
        .is_ok_and(|age| age > RELAY_ACTIVITY_WINDOW)
    {
        return false;
    }
    if evaluator
        .evaluate(client.user_id(), 0, &Capability::CONNECT)
        .allowed
    {
        return true;
    }
    let Some(sm) = server.deps.state.as_ref() else {
        return false;
    };
    for ch in sm.list_channels() {
        if evaluator
            .evaluate(client.user_id(), ch.channel_id, &Capability::CONNECT)
            .allowed
            && evaluator
                .evaluate(client.user_id(), ch.channel_id, &Capability::VIEW_CHANNEL)
                .allowed
        {
            return true;
        }
    }
    false
}

/// Updates TURN relay authorization for every connected client (`reconcileRelay`
/// in `relay.go`).
pub fn reconcile_relay(server: &TcpServer, evaluator: &RoleEvaluator) {
    let (Some(relay), Some(sm)) = (server.deps.relay.as_ref(), server.deps.state.as_ref()) else {
        return;
    };
    for member in sm.list_clients() {
        let allowed = server
            .client_by_id(&member.client_id)
            .is_some_and(|c| relay_allowed(server, evaluator, &c));
        relay.authorize(&member.client_id, allowed);
    }
}

impl RolesAdminExtension {
    /// Revokes active file transfers whose principals no longer pass
    /// `role_transfer_client` + file capability (`reconcileRoleFiles` in
    /// `role_files.go`).
    pub fn reconcile_role_files(&self, server: &TcpServer, after: &RoleEvaluator) {
        let Some(ops) = self.file_ops.as_ref() else {
            return;
        };
        ops.revoke_transfers(&|principal, scope, direction| {
            let Some(cap) = file_capability(direction) else {
                return false;
            };
            role_transfer_client(server, &principal).is_some()
                && after.evaluate(principal.user_id, scope, &cap).allowed
        });
    }

    /// Reconciles the channel tree mirror and detaches deleted channels
    /// (`reconcileRoleChannels` and `detachRoleDeletedChannels` in
    /// `role_channels.go`).
    pub async fn reconcile_role_channels(
        &self,
        server: &TcpServer,
        before: &RoleEvaluator,
        after: &RoleEvaluator,
    ) -> Result<(), AuthzError> {
        if server.deps.state.is_none() {
            return Err(AuthzError::Unavailable(None));
        }
        let Some(reconciler) = self.channel_reconciler.as_ref() else {
            // Reduced deployments without persistent channels must refuse any
            // policy tree change they cannot mirror and reconcile.
            let old = &before.policy().channels;
            let next = &after.policy().channels;
            if old.len() != next.len() {
                return Err(AuthzError::Unavailable(None));
            }
            let parents: HashMap<i64, i64> =
                old.iter().map(|c| (c.channel_id, c.parent_id)).collect();
            for ch in next {
                if parents.get(&ch.channel_id).copied() != Some(ch.parent_id) {
                    return Err(AuthzError::Unavailable(None));
                }
            }
            return Ok(());
        };
        let _meta = server.role_metadata_mu.lock().await;
        let sm = server.deps.state.clone();
        let voice = server.deps.voice.clone();
        let file_ops = self.file_ops.clone();
        let media_hooks = self.media_hooks.clone();
        reconciler
            .reconcile_role_channels(
                after.policy(),
                Box::new(move |deleted: DeleteResult| {
                    let mut errs = Vec::new();
                    if let Some(ops) = file_ops.as_ref() {
                        for &id in &deleted.channel_ids {
                            if let Err(e) = ops.tombstone_channel_data(id) {
                                errs.push(e);
                            }
                        }
                    }
                    for member in &deleted.members {
                        if let Some(v) = voice.as_ref() {
                            v.leave_channel(&member.client_id, member.channel_id);
                        }
                        if let Some(h) = media_hooks.as_ref() {
                            h.set_whisper(&member.client_id, &[], &[], false);
                        }
                        if let Some(state) = sm.as_ref() {
                            state.set_speaking(&member.client_id, false);
                            state.set_priority_speaker(&member.client_id, false);
                            state.set_sharing(&member.client_id, false);
                        }
                    }
                    if let Some(h) = media_hooks.as_ref() {
                        for &id in &deleted.channel_ids {
                            if let Err(e) = h.remove_channel_icon(id) {
                                errs.push(format!("removing channel {id} icon: {e}"));
                            }
                        }
                    }
                    if errs.is_empty() {
                        if let Some(h) = media_hooks.as_ref() {
                            for member in &deleted.members {
                                h.park_media_seat_from(&member.client_id, member.channel_id);
                            }
                        }
                        Ok(())
                    } else {
                        Err(errs.join("; "))
                    }
                }),
            )
            .await
    }

    /// Reconciles live presence, voice/video publishers, channel membership,
    /// speaking/sharing flags, whispers, and active recordings
    /// (`reconcileRoleMedia` in `role_media_reconcile.go`).
    pub async fn reconcile_role_media(
        &self,
        server: &TcpServer,
        after: &RoleEvaluator,
    ) -> Result<(), AuthzError> {
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let _meta = server.role_metadata_mu.lock().await;
        for member in sm.list_clients() {
            let Some(client) = server.client_by_id(&member.client_id) else {
                continue;
            };
            if member.status == "invisible"
                && !after
                    .evaluate(client.user_id(), 0, &Capability::ADMINISTRATOR)
                    .allowed
            {
                sm.set_status(&client.id(), "", &member.status_message);
            }
        }
        if let Some(hooks) = self.media_hooks.as_ref() {
            hooks.refresh_publishers(after);
        }
        for member in sm.list_clients() {
            let Some(client) = server.client_by_id(&member.client_id) else {
                continue;
            };
            if member.channel_id == 0 {
                continue;
            }
            let cid = client.id();
            if !after
                .evaluate(client.user_id(), member.channel_id, &Capability::CONNECT)
                .allowed
            {
                if let Some(hooks) = self.media_hooks.as_ref() {
                    hooks.forget_voice_connecting(&cid);
                }
                if let Some(ch_backend) = server.deps.channels.as_ref() {
                    if let Err(err) = ch_backend.leave_client(&cid).await
                        && !err.to_string().contains("not in a channel")
                        && !err.to_string().contains("not found")
                    {
                        return Err(AuthzError::Unavailable(Some(err.to_string())));
                    }
                } else if let Err(err) = sm.leave_channel(&cid)
                    && !matches!(
                        err,
                        noxa_state::Error::NotInChannel | noxa_state::Error::ClientNotFound
                    )
                {
                    return Err(AuthzError::Unavailable(Some(err.to_string())));
                }
                if let Some(voice) = server.deps.voice.as_ref() {
                    voice.leave_channel(&cid, member.channel_id);
                }
                if let Some(hooks) = self.media_hooks.as_ref() {
                    hooks.park_media_seat(&cid);
                }
            }
            if !after
                .evaluate(client.user_id(), member.channel_id, &Capability::SPEAK)
                .allowed
            {
                sm.set_speaking(&cid, false);
            }
            if !after
                .evaluate(
                    client.user_id(),
                    member.channel_id,
                    &Capability::PRIORITY_SPEAKER,
                )
                .allowed
            {
                sm.set_priority_speaker(&cid, false);
            }
            if !after
                .evaluate(
                    client.user_id(),
                    member.channel_id,
                    &Capability::SHARE_SCREEN,
                )
                .allowed
            {
                sm.set_sharing(&cid, false);
                if let Some(hooks) = self.media_hooks.as_ref() {
                    hooks.revoke_video(&cid, SLOT_SCREEN);
                }
            }
            if !after
                .evaluate(
                    client.user_id(),
                    member.channel_id,
                    &Capability::SHARE_CAMERA,
                )
                .allowed
                && let Some(hooks) = self.media_hooks.as_ref()
            {
                hooks.revoke_video(&cid, SLOT_CAM);
            }
            if !after
                .evaluate(client.user_id(), member.channel_id, &Capability::WHISPER)
                .allowed
                && let Some(hooks) = self.media_hooks.as_ref()
            {
                hooks.set_whisper(&cid, &[], &[], false);
            }
        }

        let mut revoked = self.recordings.snapshot();
        revoked.retain(|recording| {
            let (owner_id, channel_id) = (recording.owner_user_id, recording.channel_id);
            self.recordings.is_revoked(channel_id)
                || !after
                    .evaluate(owner_id, channel_id, &Capability::RECORD_CHANNEL)
                    .allowed
        });
        self.recordings
            .stop_revoked(server, self.media_hooks.as_ref(), revoked)
            .await
            .map_err(|err| AuthzError::Unavailable(Some(err)))
    }

    /// Reconciles chat scope keys, explicit subscriptions, and pushes updated
    /// subscription state + role-filtered snapshots to every connected client
    /// (`reconcileRoleChat` in `role_chat_reconcile.go`).
    pub async fn reconcile_role_chat(
        &self,
        server: &TcpServer,
        before: &RoleEvaluator,
        after: &RoleEvaluator,
    ) -> Result<(), AuthzError> {
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let Some(chat_keys) = self.chat_keys.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        if !chat_keys.configured() {
            return Err(AuthzError::Unavailable(None));
        }

        let present: HashSet<i64> = after
            .policy()
            .channels
            .iter()
            .map(|c| c.channel_id)
            .collect();
        for ch in &before.policy().channels {
            if !present.contains(&ch.channel_id) {
                chat_keys.forget_deleted_scope(ch.channel_id).await;
            }
        }

        for member in sm.list_clients() {
            let Some(client) = server.client_by_id(&member.client_id) else {
                continue;
            };
            let revoked: Vec<i64> = sm
                .subscriptions(&client.id())
                .into_iter()
                .filter(|&scope| {
                    !after
                        .evaluate(client.user_id(), scope, &Capability::VIEW_CHANNEL)
                        .allowed
                })
                .collect();
            if !revoked.is_empty() {
                sm.unsubscribe(&client.id(), &revoked);
            }
        }

        // Rotate every revoked read scope synchronously; skip unused scopes
        // without minting new keys.
        for scope in revoked_read_scopes(before, after) {
            match chat_keys.current(scope).await {
                Err(ChatKeyError::NoScopeKey) => continue,
                Err(err) => return Err(AuthzError::Unavailable(Some(err.to_string()))),
                Ok(_) => {}
            }
            let (new_gen, _) = match chat_keys.rotate(scope).await {
                Ok(pair) => pair,
                Err(err) => {
                    return Err(AuthzError::Unavailable(Some(format!(
                        "rotate revoked scope {scope}: {err}"
                    ))));
                }
            };
            let mut recipients = Vec::new();
            for member in sm.list_clients() {
                if scope != 0
                    && member.channel_id != scope
                    && !sm.is_subscribed(&member.client_id, scope)
                {
                    continue;
                }
                if let Some(client) = server.client_by_id(&member.client_id)
                    && after
                        .evaluate(client.user_id(), scope, &Capability::VIEW_CHANNEL)
                        .allowed
                {
                    recipients.push(client);
                }
            }
            // Bounded fanout (RECONCILE_FANOUT_WORKERS = 16).
            let sem = Arc::new(tokio::sync::Semaphore::new(RECONCILE_FANOUT_WORKERS));
            let mut handles = Vec::with_capacity(recipients.len());
            for client in recipients {
                let permit = Arc::clone(&sem)
                    .acquire_owned()
                    .await
                    .map_err(|_| AuthzError::Unavailable(None))?;
                let pub_key = sm
                    .get_client(&client.id())
                    .map(|m| m.e2e_public_key)
                    .filter(|k| !k.is_empty())
                    .unwrap_or_else(|| client.x25519());
                if pub_key.is_empty() {
                    drop(permit);
                    continue;
                }
                let keys = Arc::clone(chat_keys);
                let client_clone = Arc::clone(&client);
                handles.push(tokio::spawn(async move {
                    let _permit = permit;
                    let Ok(sealed) = keys.seal_for(scope, new_gen, &pub_key).await else {
                        client_clone.close_connection();
                        return;
                    };
                    let Ok(frame) = noxa_netproto::encode(MSG_CHANNEL_KEY, &sealed) else {
                        client_clone.close_connection();
                        return;
                    };
                    client_clone.queue_frame(frame, METADATA_WRITE_CEILING);
                }));
            }
            for h in handles {
                let _ = h.await;
            }
        }

        // Publish updated subscription sets and filtered snapshots to every
        // connected client; slow peers are closed so they reconnect cleanly.
        let all_clients: Vec<Arc<Client>> = sm
            .list_clients()
            .into_iter()
            .filter_map(|m| server.client_by_id(&m.client_id))
            .collect();
        for client in all_clients {
            let ids: Vec<i64> = server
                .subscription_set(&client)
                .into_iter()
                .filter(|&id| {
                    after
                        .evaluate(client.user_id(), id, &Capability::VIEW_CHANNEL)
                        .allowed
                })
                .collect();
            let snapshot = server.build_decorated_role_snapshot(&client, after);
            let digest = compute_snapshot_digest(&snapshot);
            let sub_frame = noxa_netproto::encode(
                MSG_SUBSCRIPTION_STATE,
                &SubscriptionState { channel_ids: ids },
            )
            .ok();
            let snap_frame = serde_json::to_vec(&snapshot)
                .ok()
                .map(|raw| Frame::new(MSG_SNAPSHOT.raw(), raw));
            let (Some(sub_f), Some(snap_f)) = (sub_frame, snap_frame) else {
                client.close_connection();
                continue;
            };
            client.queue_frame(sub_f, METADATA_WRITE_CEILING);
            if let Some(d) = digest {
                client.record_snapshot_digest(d);
            }
            client.queue_frame(snap_f, METADATA_WRITE_CEILING);
        }
        Ok(())
    }

    /// Joins ALL live revocation barriers under the exclusive policy gate
    /// (`reconcileRolePolicy` / `ReconcileRolePolicy` in `role_reconcile.go`).
    /// Attempts every subsystem even if one fails so a failed recording stop
    /// never leaves old file links or chat keys valid.
    pub async fn reconcile_role_policy(
        &self,
        server: &TcpServer,
        before: &RoleEvaluator,
        after: &RoleEvaluator,
    ) -> Result<(), AuthzError> {
        reconcile_relay(server, after);
        self.reconcile_role_files(server, after);
        let channel_err = self.reconcile_role_channels(server, before, after).await;
        let media_err = self.reconcile_role_media(server, after).await;
        if let Some(ext) = server.deps.extension_dispatcher.as_ref() {
            ext.on_policy_reconcile(server, after).await;
        }
        let chat_err = self.reconcile_role_chat(server, before, after).await;

        let mut errs = Vec::new();
        if let Err(e) = channel_err {
            errs.push(e.to_string());
        }
        if let Err(e) = media_err {
            errs.push(e.to_string());
        }
        if let Err(e) = chat_err {
            errs.push(e.to_string());
        }
        if !errs.is_empty() {
            return Err(AuthzError::Unavailable(Some(errs.join("; "))));
        }

        if let (Some(hooks), Some(sm)) = (self.media_hooks.as_ref(), server.deps.state.as_ref()) {
            for member in sm.list_clients() {
                if member.channel_id > 0 {
                    hooks.refresh_subscriber(&member.client_id);
                }
            }
        }
        Ok(())
    }

    /// Non-blocking real-time media packet authorization guard (`guardRoleMedia`
    /// in `role_media.go`). Pins authorization through `write()` using
    /// `try_with_policy` and ascending-ID `try_read` media fences.
    pub fn guard_role_media<W>(
        &self,
        server: &TcpServer,
        delivery: &MediaDelivery,
        write: W,
    ) -> Result<(), AuthzError>
    where
        W: FnOnce() -> Result<(), AuthzError>,
    {
        let Some(sm) = server.deps.state.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let Some(authority) = self.authority.as_ref() else {
            return Err(AuthzError::Unavailable(None));
        };
        let mut write = Some(write);
        authority.try_with_policy(Box::new(|evaluator: &RoleEvaluator| {
            let Some(sender) = server.client_by_id(&delivery.sender_id) else {
                return Ok(());
            };
            if !sender.is_authed()
                || sender.session_revoked()
                || sender.rules_blocked()
                || delivery.channel_id <= 0
            {
                return Ok(());
            }
            let recipient = if delivery.tap {
                None
            } else {
                let Some(r) = server.client_by_id(&delivery.recipient_id) else {
                    return Ok(());
                };
                if !r.is_authed() || r.session_revoked() || r.rules_blocked() {
                    return Ok(());
                }
                Some(r)
            };

            let sender_id = sender.id();
            let recipient_id = recipient.as_ref().map(|r| r.id());
            let (first_client, second_client) = match (recipient.as_ref(), recipient_id.as_deref())
            {
                (Some(r), Some(rid)) if rid != sender_id => {
                    if sender_id.as_str() <= rid {
                        (sender.as_ref(), Some(r.as_ref()))
                    } else {
                        (r.as_ref(), Some(sender.as_ref()))
                    }
                }
                _ => (sender.as_ref(), None),
            };

            let Some(_first_guard) = first_client.try_read_media_fence() else {
                return Ok(());
            };
            let _second_guard = match second_client {
                Some(c) => match c.try_read_media_fence() {
                    Some(g) => Some(g),
                    None => return Ok(()),
                },
                None => None,
            };
            if !sender.is_authed() || sender.session_revoked() || sender.rules_blocked() {
                return Ok(());
            }
            if let Some(ref r) = recipient
                && (!r.is_authed() || r.session_revoked() || r.rules_blocked())
            {
                return Ok(());
            }

            let Some(source) = sm.media_state(&sender_id) else {
                return Ok(());
            };
            if source.channel_id != delivery.channel_id {
                return Ok(());
            }
            let channel_id = source.channel_id;

            let target = if let Some(ref r) = recipient {
                match sm.media_state(&r.id()) {
                    Some(t) => Some(t),
                    None => return Ok(()),
                }
            } else {
                None
            };

            let audio = delivery.slot == SLOT_MIC || delivery.slot == SLOT_SCREEN_AUDIO;
            if audio && (source.server_muted || target.as_ref().is_some_and(|t| t.server_deafened))
            {
                return Ok(());
            }

            let capability = match delivery.slot.as_str() {
                SLOT_MIC => &Capability::SPEAK,
                SLOT_CAM => &Capability::SHARE_CAMERA,
                SLOT_SCREEN | SLOT_SCREEN_AUDIO => &Capability::SHARE_SCREEN,
                _ => return Ok(()),
            };
            if !evaluator
                .evaluate(sender.user_id(), channel_id, capability)
                .allowed
            {
                return Ok(());
            }
            if delivery.slot == SLOT_SCREEN_AUDIO
                && !evaluator
                    .evaluate(sender.user_id(), channel_id, &Capability::SPEAK)
                    .allowed
            {
                return Ok(());
            }

            if delivery.tap {
                if self.recordings.is_revoked(channel_id) {
                    return Ok(());
                }
                let Some(owner_id) = self.recordings.owner(channel_id) else {
                    return Ok(());
                };
                if !evaluator
                    .evaluate(owner_id, channel_id, &Capability::RECORD_CHANNEL)
                    .allowed
                {
                    return Ok(());
                }
            } else {
                let r = recipient.as_ref().expect("non-tap has recipient");
                let t = target.as_ref().expect("non-tap has target media state");
                if source.hidden
                    && sender.unique_id() != r.unique_id()
                    && !evaluator
                        .evaluate(r.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed
                {
                    return Ok(());
                }
                let receiver_channel_id = t.channel_id;
                if receiver_channel_id <= 0
                    || receiver_channel_id != delivery.recipient_channel_id
                    || !evaluator
                        .evaluate(r.user_id(), receiver_channel_id, &Capability::CONNECT)
                        .allowed
                {
                    return Ok(());
                }
                if delivery.whisper {
                    if !evaluator
                        .evaluate(sender.user_id(), channel_id, &Capability::WHISPER)
                        .allowed
                        || !evaluator
                            .evaluate(sender.user_id(), receiver_channel_id, &Capability::WHISPER)
                            .allowed
                        || !evaluator
                            .evaluate(r.user_id(), channel_id, &Capability::VIEW_CHANNEL)
                            .allowed
                    {
                        return Ok(());
                    }
                } else if receiver_channel_id != channel_id {
                    return Ok(());
                }
            }

            if let Some(w) = write.take() {
                return w();
            }
            Ok(())
        }))
    }

    /// Acquires a shared `CONNECT` role-channel lease for server-initiated
    /// WebRTC renegotiation offers (matching Go `internal/server/tcp.go:588-600`).
    /// Holds the shared policy lease and a shared `client.role_action_mu` read
    /// fence until the returned guard is dropped: they keep out every policy
    /// change and every move or removal of this client. `role_metadata_mu` would
    /// only make everybody else wait while the offer is built and sent.
    pub async fn acquire_role_offer_lease(
        &self,
        server: &TcpServer,
        client_id: &str,
    ) -> Result<RoleOfferLeaseGuard, AuthzError> {
        let client = server
            .client_by_id(client_id)
            .ok_or(AuthzError::RoleForbidden)?;
        let policy = self.acquire_shared_policy(server).await?;
        let action = client.read_role_action_owned().await;
        if !client.is_authed() || client.session_revoked() || client.rules_blocked() {
            return Err(AuthzError::RoleForbidden);
        }
        let state = server
            .deps
            .state
            .as_ref()
            .ok_or(AuthzError::Unavailable(None))?;
        let (channel_id, _) = state
            .client_channel_state(&client.id())
            .ok_or(AuthzError::RoleForbidden)?;
        if channel_id <= 0
            || !policy
                .evaluate(client.user_id(), channel_id, &Capability::CONNECT)
                .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(RoleOfferLeaseGuard {
            _policy: policy,
            _action: action,
        })
    }
}

/// RAII lease guard returned by [`RolesAdminExtension::acquire_role_offer_lease`],
/// pinning the shared policy lease and shared client `role_action_mu` read
/// fence across a renegotiation offer send.
pub struct RoleOfferLeaseGuard {
    _policy: crate::role_management::PolicyLease,
    _action: tokio::sync::OwnedRwLockReadGuard<()>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::{Deps, StaticRoleAuthority};
    use noxa_authorization::{ChannelPolicy, Role, RolePolicy};
    use noxa_netproto::{JoinChannel, MSG_JOIN_CHANNEL, encode};
    use std::time::Duration;

    /// The server's offer is on its way to a client, who leaves at that moment:
    /// only this client waits for it.
    #[tokio::test]
    async fn an_offer_on_its_way_holds_up_only_its_own_client() {
        let state = Arc::new(noxa_state::Manager::new());
        state.add_channel(noxa_state::Channel {
            channel_id: 1,
            ..Default::default()
        });
        let policy = RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 1,
            roles: vec![Role {
                id: 1,
                name: "@everyone".into(),
                permissions: vec![Capability::VIEW_CHANNEL, Capability::CONNECT],
                ..Default::default()
            }],
            channels: vec![ChannelPolicy {
                channel_id: 1,
                ..Default::default()
            }],
            ..Default::default()
        };
        let server = TcpServer::new(
            noxa_config::Config::default(),
            Deps {
                state: Some(Arc::clone(&state)),
                authority: Some(Arc::new(StaticRoleAuthority::new(policy))),
                ..Default::default()
            },
        );
        let (ours, _page) = tokio::io::duplex(4096);
        let address = "127.0.0.1:1001".to_string();
        let client = Client::new(
            "c1".into(),
            address,
            false,
            String::new(),
            "tls",
            Some(Box::new(ours)),
        );
        client.set_identity("carol", "Carol", 3, false);
        state.add_client(noxa_state::Client {
            client_id: "c1".into(),
            user_id: 3,
            unique_id: "carol".into(),
            channel_id: 1,
            ..Default::default()
        });
        server.register_client(&client);
        let free = || async {
            let wait = Duration::from_secs(5);
            tokio::time::timeout(wait, server.role_metadata_mu.lock())
                .await
                .is_ok()
        };

        let lease = RolesAdminExtension::new()
            .acquire_role_offer_lease(&server, "c1")
            .await
            .unwrap();
        assert!(free().await, "the offer holds up everybody");

        let content = crate::ChatContentExtension::new();
        let frame = encode(MSG_JOIN_CHANNEL, &JoinChannel::default()).unwrap();
        let leave = content.handle_join_channel(&server, &client, MSG_JOIN_CHANNEL, &frame);
        tokio::pin!(leave);
        let early = tokio::time::timeout(Duration::from_millis(50), &mut leave).await;
        assert!(early.is_err(), "moved in the middle of the offer");
        assert!(free().await, "the client who leaves holds up everybody");

        drop(lease);
        leave.await.unwrap();
        assert_eq!(state.get_client("c1").unwrap().channel_id, 0);
    }
}
