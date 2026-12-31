//! Runtime media limits management, transactional commit, and ordered
//! per-client publication (port of `media_limits_commit.go`,
//! `media_limits_management.go`, and `media_limits_publication.go`).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_netproto::{
    AuthResponse, Frame, MSG_AUTH_RESPONSE, MSG_MEDIA_LIMITS_CHANGED, MSG_MEDIA_LIMITS_SAVED,
    MediaLimits, MediaLimitsChanged, MediaLimitsSaved, MediaLimitsSet, MessageType, decode, encode,
};
use noxa_webrtc::{CancelFlag, VideoBounds, Voice as WebRtcVoice};
use tokio::task::AbortHandle;

use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_UNAVAILABLE, METADATA_WRITE_CEILING,
    TcpServer,
};

/// Internal queue marker, never sent directly to clients. The writer reads the
/// current limits rather than replaying a possibly obsolete snapshot
/// (`mediaLimitsNotification` in `media_limits_publication.go`).
pub const MEDIA_LIMITS_NOTIFICATION: &str = r#"{"type":"_media_limits_changed"}"#;

/// Async persistence callback passed into [`MediaLimitsCommitter::commit_video_limits`].
pub type PersistMediaLimitsFn =
    Box<dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<(), BackendError>> + Send>> + Send>;

/// Voice backend hook coordinating video bitrate and dimension limit updates
/// atomically with persistence (`mediaLimitsCommitter` in `media_limits_commit.go`).
#[async_trait]
pub trait MediaLimitsCommitter: Send + Sync {
    async fn commit_video_limits(
        &self,
        bitrate: i64,
        bounds: VideoBounds,
        persist: PersistMediaLimitsFn,
    ) -> Result<(), BackendError>;
}

/// Production [`MediaLimitsCommitter`] backed by `Arc<noxa_webrtc::Voice>`.
pub struct WebRtcMediaLimitsCommitter {
    voice: Arc<WebRtcVoice>,
    timeout: Duration,
}

impl WebRtcMediaLimitsCommitter {
    #[must_use]
    pub fn new(voice: Arc<WebRtcVoice>) -> Self {
        Self {
            voice,
            timeout: Duration::from_secs(5),
        }
    }

    #[must_use]
    pub fn with_timeout(voice: Arc<WebRtcVoice>, timeout: Duration) -> Self {
        Self { voice, timeout }
    }
}

struct CancelOnDrop {
    flag: Arc<CancelFlag>,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.flag.cancel();
    }
}

#[async_trait]
impl MediaLimitsCommitter for WebRtcMediaLimitsCommitter {
    async fn commit_video_limits(
        &self,
        bitrate: i64,
        bounds: VideoBounds,
        persist: PersistMediaLimitsFn,
    ) -> Result<(), BackendError> {
        let voice = Arc::clone(&self.voice);
        let deadline = Instant::now() + self.timeout;
        let cancel = Arc::new(CancelFlag::new());
        let _cancel_guard = CancelOnDrop {
            flag: Arc::clone(&cancel),
        };
        let cancel_blocking = Arc::clone(&cancel);
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel::<()>();
        let (done_tx, done_rx) = std::sync::mpsc::channel::<Result<(), String>>();

        let blocking = tokio::task::spawn_blocking(move || {
            voice
                .commit_video_limits(
                    bitrate,
                    bounds,
                    Some(&cancel_blocking),
                    Some(deadline),
                    Some(move || {
                        if ready_tx.send(()).is_err() {
                            return Err(noxa_webrtc::PeerError::Other(
                                "context canceled".to_owned(),
                            ));
                        }
                        // Bounded async persistence below is the single
                        // deadline authority; wait for its final outcome (or
                        // sender disconnect on cancellation) so a confirmed
                        // persistence success is never discarded by a second
                        // timeout here.
                        match done_rx.recv() {
                            Ok(Ok(())) => Ok(()),
                            Ok(Err(msg)) => Err(noxa_webrtc::PeerError::Other(msg)),
                            Err(_) => {
                                Err(noxa_webrtc::PeerError::Other("context canceled".to_owned()))
                            }
                        }
                    }),
                )
                .map_err(|e| BackendError::Internal(e.to_string()))
        });

        // Wait natively on the async task until `voice.commit_video_limits`
        // holds its locks and invokes the commit hook, then await `persist()`
        // bounded strictly by `deadline` without blocking any Tokio worker.
        if ready_rx.await.is_ok() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let persist_res = if remaining.is_zero() {
                Err("context deadline exceeded".to_owned())
            } else {
                match tokio::time::timeout(remaining, persist()).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(e)) => Err(e.to_string()),
                    Err(_) => Err("context deadline exceeded".to_owned()),
                }
            };
            let _ = done_tx.send(persist_res);
        } else {
            drop(done_tx);
        }

        blocking
            .await
            .map_err(|e| BackendError::Internal(format!("media limits commit task failed: {e}")))?
    }
}

/// Error returned by [`MediaLimitsManager::save_media_limits`].
#[derive(Debug)]
pub enum MediaLimitsError {
    Invalid,
    Unavailable(String),
    RevisionExhausted,
    SaveFailed(String),
    Role(AuthzError),
}

impl std::fmt::Display for MediaLimitsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid => f.write_str("invalid media limits"),
            Self::Unavailable(msg) => f.write_str(msg),
            Self::RevisionExhausted => f.write_str("media limit revision exhausted"),
            Self::SaveFailed(msg) => f.write_str(msg),
            Self::Role(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for MediaLimitsError {}

#[derive(Debug, Default)]
struct ClientDeliveryState {
    ready: bool,
    delivered: u64,
    pending: u64,
    timer_generation: u64,
    timer_abort: Option<AbortHandle>,
}

/// Tracks media limits revision and per-client delivery deadlines
/// (`media_limits_publication.go`, `media_limits_commit.go`,
/// `media_limits_management.go`).
pub struct MediaLimitsManager {
    revision: Mutex<u64>,
    deliveries: Arc<Mutex<HashMap<String, ClientDeliveryState>>>,
    uncertain: Mutex<bool>,
}

impl Default for MediaLimitsManager {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaLimitsManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            revision: Mutex::new(0),
            deliveries: Arc::new(Mutex::new(HashMap::new())),
            uncertain: Mutex::new(false),
        }
    }

    async fn read_persisted_limits(
        settings: &Arc<dyn crate::deps::ServerSettingsStore>,
    ) -> Result<Option<MediaLimits>, BackendError> {
        let rows = tokio::time::timeout(
            Duration::from_secs(3),
            settings.get_plain_server_settings(&[
                "video_max_bitrate",
                "video_max_width",
                "video_max_height",
            ]),
        )
        .await
        .map_err(|_| BackendError::Unavailable("reading media limits timed out".to_string()))??;
        let (Some(b), Some(w), Some(h)) = (
            rows.get("video_max_bitrate")
                .and_then(|s| s.parse::<i64>().ok()),
            rows.get("video_max_width")
                .and_then(|s| s.parse::<i64>().ok()),
            rows.get("video_max_height")
                .and_then(|s| s.parse::<i64>().ok()),
        ) else {
            return Ok(None);
        };
        let parsed = MediaLimits {
            video_max_bitrate: b,
            video_max_width: w,
            video_max_height: h,
        };
        if parsed.valid() {
            Ok(Some(parsed))
        } else {
            Ok(None)
        }
    }

    fn is_uncertain_outcome(err: &BackendError) -> bool {
        let lower = err.to_string().to_ascii_lowercase();
        lower.contains("deadline") || lower.contains("timed out") || lower.contains("canceled")
    }

    async fn reconcile_uncertain_locked(
        &self,
        server: &TcpServer,
        settings: &Arc<dyn crate::deps::ServerSettingsStore>,
        committer: &Arc<dyn MediaLimitsCommitter>,
    ) -> Result<Option<MediaLimits>, MediaLimitsError> {
        let persisted = Self::read_persisted_limits(settings)
            .await
            .map_err(|e| MediaLimitsError::SaveFailed(format!("reconciling media limits: {e}")))?;
        if let Some(db_limits) = persisted {
            let current = self.snapshot(server).limits;
            if db_limits != current {
                let width = i32::try_from(db_limits.video_max_width)
                    .map_err(|_| MediaLimitsError::Invalid)?;
                let height = i32::try_from(db_limits.video_max_height)
                    .map_err(|_| MediaLimitsError::Invalid)?;
                let bounds = VideoBounds { width, height };
                let noop_persist: PersistMediaLimitsFn = Box::new(|| Box::pin(async { Ok(()) }));
                committer
                    .commit_video_limits(db_limits.video_max_bitrate, bounds, noop_persist)
                    .await
                    .map_err(|e| {
                        MediaLimitsError::SaveFailed(format!(
                            "reconciling engine media limits: {e}"
                        ))
                    })?;
                self.publish_locked(server, db_limits)?;
            }
        }
        *self.uncertain.lock().unwrap_or_else(|e| e.into_inner()) = false;
        Ok(persisted)
    }

    /// Sets the revision counter directly (used by tests for exhaustion checks).
    pub fn set_revision_for_test(&self, rev: u64) {
        *self.revision.lock().unwrap_or_else(|e| e.into_inner()) = rev;
    }

    /// Reports whether runtime media limits management is supported by this
    /// server configuration (`supportsMediaLimitsManagement`).
    #[must_use]
    pub fn supports_management(
        server: &TcpServer,
        committer: Option<&Arc<dyn MediaLimitsCommitter>>,
    ) -> bool {
        server.deps.authority.is_some() && server.deps.settings.is_some() && committer.is_some()
    }

    /// Returns the current media limits and revision snapshot
    /// (`mediaLimitsSnapshot` in `media_limits_publication.go`).
    #[must_use]
    pub fn snapshot(&self, server: &TcpServer) -> MediaLimitsChanged {
        let cfg = server.cfg.read().unwrap_or_else(|e| e.into_inner());
        let rev = *self.revision.lock().unwrap_or_else(|e| e.into_inner());
        MediaLimitsChanged {
            revision: rev,
            limits: MediaLimits {
                video_max_bitrate: cfg.video_max_bitrate,
                video_max_width: cfg.video_max_width,
                video_max_height: cfg.video_max_height,
            },
        }
    }

    /// Post-commit publication step. Caller must hold `server.config_save_mu`
    /// and have already persisted/applied `limits` (`publishMediaLimitsLocked`).
    pub fn publish_locked(
        &self,
        server: &TcpServer,
        limits: MediaLimits,
    ) -> Result<(), MediaLimitsError> {
        if !limits.valid() {
            return Err(MediaLimitsError::Invalid);
        }
        {
            let mut cfg = server.cfg.write().unwrap_or_else(|e| e.into_inner());
            let current = MediaLimits {
                video_max_bitrate: cfg.video_max_bitrate,
                video_max_width: cfg.video_max_width,
                video_max_height: cfg.video_max_height,
            };
            if current == limits {
                return Ok(());
            }
            let mut rev = self.revision.lock().unwrap_or_else(|e| e.into_inner());
            if *rev == u64::MAX {
                return Err(MediaLimitsError::RevisionExhausted);
            }
            cfg.video_max_bitrate = limits.video_max_bitrate;
            cfg.video_max_width = limits.video_max_width;
            cfg.video_max_height = limits.video_max_height;
            *rev += 1;
        }
        self.notify_changed(server);
        Ok(())
    }

    /// Queues a `MEDIA_LIMITS_NOTIFICATION` for every ready client and arms a
    /// 5-second delivery deadline (`notifyMediaLimitsChanged`).
    pub fn notify_changed(&self, server: &TcpServer) {
        let revision = self.snapshot(server).revision;
        let clients = server.all_clients();
        for client in clients {
            if !self.begin_delivery(&client, revision, Duration::from_secs(5)) {
                continue;
            }
            let enqueue_err = match server.deps.broadcast.as_ref() {
                None => Err("media notification queue unavailable".to_string()),
                Some(bc) => bc
                    .broadcast_to_client(&client.id(), MEDIA_LIMITS_NOTIFICATION.as_bytes())
                    .map_err(|e| e.to_string()),
            };
            if let Err(err) = enqueue_err {
                tracing::warn!(
                    client_id = %client.id(),
                    error = %err,
                    "closing connection after media notification queue failure"
                );
                self.stop_delivery(&client.id());
                client.close_connection();
            }
        }
    }

    /// Saves, commits, publishes, and audits new runtime video limits
    /// (`saveMediaLimits` in `media_limits_commit.go`). Caller must already have
    /// verified `ManageServer` authorization.
    pub async fn save_media_limits(
        &self,
        server: &TcpServer,
        committer: Option<&Arc<dyn MediaLimitsCommitter>>,
        actor: &str,
        limits: MediaLimits,
    ) -> Result<MediaLimitsChanged, MediaLimitsError> {
        self.save_media_limits_inner(server, committer, None, actor, limits)
            .await
    }

    async fn save_media_limits_inner(
        &self,
        server: &TcpServer,
        committer: Option<&Arc<dyn MediaLimitsCommitter>>,
        client: Option<&Client>,
        actor: &str,
        limits: MediaLimits,
    ) -> Result<MediaLimitsChanged, MediaLimitsError> {
        if !limits.valid() {
            return Err(MediaLimitsError::Invalid);
        }
        let Some(settings) = server.deps.settings.clone() else {
            return Err(MediaLimitsError::Unavailable(
                "settings backend unavailable".to_string(),
            ));
        };
        let Some(committer) = committer else {
            return Err(MediaLimitsError::Unavailable(
                "media limits committer unavailable".to_string(),
            ));
        };
        let Some(_save_guard) = server
            .config_save_mu
            .lock_timeout(Duration::from_secs(5))
            .await
        else {
            return Err(MediaLimitsError::SaveFailed(
                "timed out waiting for config save lock".to_string(),
            ));
        };
        if let Some(client) = client {
            let _action = client.lock_role_request().await;
            server
                .require_role_access(client, 0, &Capability::MANAGE_SERVER)
                .map_err(MediaLimitsError::Role)?;
        }
        // If a prior save ended with an uncertain timeout, reconcile DB state
        // into the live engine before admitting any new save.
        if *self.uncertain.lock().unwrap_or_else(|e| e.into_inner()) {
            self.reconcile_uncertain_locked(server, &settings, committer)
                .await?;
        }
        let current = self.snapshot(server);
        if current.limits != limits && current.revision == u64::MAX {
            return Err(MediaLimitsError::RevisionExhausted);
        }
        let mut values = HashMap::with_capacity(3);
        values.insert(
            "video_max_bitrate".to_string(),
            limits.video_max_bitrate.to_string(),
        );
        values.insert(
            "video_max_width".to_string(),
            limits.video_max_width.to_string(),
        );
        values.insert(
            "video_max_height".to_string(),
            limits.video_max_height.to_string(),
        );
        let width = i32::try_from(limits.video_max_width).map_err(|_| MediaLimitsError::Invalid)?;
        let height =
            i32::try_from(limits.video_max_height).map_err(|_| MediaLimitsError::Invalid)?;
        let bounds = VideoBounds { width, height };
        let settings_persist = Arc::clone(&settings);
        let persist: PersistMediaLimitsFn = Box::new(move || {
            Box::pin(async move { settings_persist.set_server_settings(&values, 0).await })
        });
        if let Err(err) = committer
            .commit_video_limits(limits.video_max_bitrate, bounds, persist)
            .await
        {
            if Self::is_uncertain_outcome(&err) {
                *self.uncertain.lock().unwrap_or_else(|e| e.into_inner()) = true;
                // Reconcile immediately: if the DB commit actually landed before
                // the timeout fired, bring the engine + live snapshot in sync
                // rather than silently retaining stale limits.
                if let Ok(Some(db_limits)) = self
                    .reconcile_uncertain_locked(server, &settings, committer)
                    .await
                    && db_limits == limits
                {
                    let result = self.snapshot(server);
                    let detail = format!(
                        "video_bitrate={} width={} height={}",
                        limits.video_max_bitrate, limits.video_max_width, limits.video_max_height
                    );
                    let _ = tokio::time::timeout(
                        Duration::from_secs(5),
                        server.audit(actor, "media_limits_set", "server", &detail),
                    )
                    .await;
                    return Ok(result);
                }
            }
            return Err(MediaLimitsError::SaveFailed(format!(
                "saving media limits: {err}"
            )));
        }

        // Once persistence confirms success, publish unconditionally.
        *self.uncertain.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.publish_locked(server, limits)?;
        let result = self.snapshot(server);
        let detail = format!(
            "video_bitrate={} width={} height={}",
            limits.video_max_bitrate, limits.video_max_width, limits.video_max_height
        );
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            server.audit(actor, "media_limits_set", "server", &detail),
        )
        .await;
        Ok(result)
    }

    /// Handles `MsgMediaLimitsSet` (`handleMediaLimitsSet` in
    /// `media_limits_management.go`).
    pub async fn handle_media_limits_set(
        &self,
        server: &TcpServer,
        committer: Option<&Arc<dyn MediaLimitsCommitter>>,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let request: MediaLimitsSet = match decode(Some(frame)) {
            Ok(r) => r,
            Err(err) => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        &format!("malformed media_limits_set: {err}"),
                    )
                    .await;
            }
        };
        let (limits, valid) = request.limits();
        if !valid {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "media limits require valid bitrate, width and height",
                )
                .await;
        }
        if server.deps.authority.is_none() {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "media limit management requires roles-v1 authorization",
                )
                .await;
        }
        if let Err(err) = server.require_role_access(client, 0, &Capability::MANAGE_SERVER) {
            return server.send_role_error(client, origin, err).await;
        }
        match self
            .save_media_limits_inner(server, committer, Some(client), &client.unique_id(), limits)
            .await
        {
            Ok(result) => {
                let saved = MediaLimitsSaved {
                    revision: result.revision,
                    limits: result.limits,
                };
                server
                    .write_committed_reply(client, MSG_MEDIA_LIMITS_SAVED, &saved)
                    .await
            }
            Err(MediaLimitsError::Role(err)) => server.send_role_error(client, origin, err).await,
            Err(MediaLimitsError::Invalid) => {
                server
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid media limits")
                    .await
            }
            Err(_) => {
                server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "saving media limits failed",
                    )
                    .await
            }
        }
    }

    /// Writes `AuthResponse` stamped with the current media limits and arms
    /// subsequent media-limits delivery (`writeAuthenticationResponse`).
    pub async fn write_authentication_response(
        &self,
        server: &TcpServer,
        client: &Client,
        mut response: AuthResponse,
    ) -> Result<(), DispatchError> {
        self.write_authentication_response_mut(server, client, &mut response)
            .await
    }

    /// Mutable variant of [`Self::write_authentication_response`] used by
    /// `ExtensionDispatcher::write_auth_response`.
    pub async fn write_authentication_response_mut(
        &self,
        server: &TcpServer,
        client: &Client,
        response: &mut AuthResponse,
    ) -> Result<(), DispatchError> {
        let deadline = Instant::now() + METADATA_WRITE_CEILING;
        let Some(_guard) = client.wmu.lock_timeout(METADATA_WRITE_CEILING).await else {
            client.close_connection();
            return Err(DispatchError::WriteTimeout);
        };
        self.mark_ready(&client.id(), response.ok);
        let limits = self.snapshot(server);
        response.media_limits = Some(limits.limits);
        response.media_limits_revision = limits.revision;
        let frame = encode(MSG_AUTH_RESPONSE, response)
            .map_err(|e| DispatchError::Protocol(e.to_string()))?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            client.close_connection();
            return Err(DispatchError::WriteTimeout);
        }
        client.write_frame_with_timeout(&frame, remaining).await?;
        self.complete_delivery(&client.id(), limits.revision);
        Ok(())
    }

    /// Writes the current `MsgMediaLimitsChanged` to `client` and completes
    /// pending delivery tracking (`writeCurrentMediaLimits`).
    pub async fn write_current_media_limits(
        &self,
        server: &TcpServer,
        client: &Client,
    ) -> Result<(), DispatchError> {
        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        let Some(_guard) = client.wmu.lock_timeout(timeout).await else {
            client.close_connection();
            return Err(DispatchError::WriteTimeout);
        };
        if !client.is_authed() {
            return Ok(());
        }
        let limits = self.snapshot(server);
        if limits.revision == 0 {
            return Ok(());
        }
        let frame = encode(MSG_MEDIA_LIMITS_CHANGED, &limits)
            .map_err(|e| DispatchError::Protocol(e.to_string()))?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            client.close_connection();
            return Err(DispatchError::WriteTimeout);
        }
        client.write_frame_with_timeout(&frame, remaining).await?;
        self.complete_delivery(&client.id(), limits.revision);
        Ok(())
    }

    pub fn mark_ready(&self, client_id: &str, ready: bool) {
        let mut map = self.deliveries.lock().unwrap_or_else(|e| e.into_inner());
        if !ready {
            if let Some(mut entry) = map.remove(client_id)
                && let Some(abort) = entry.timer_abort.take()
            {
                abort.abort();
            }
            return;
        }
        let entry = map.entry(client_id.to_string()).or_default();
        entry.ready = true;
    }

    /// Marks `client` as awaiting delivery of `revision` and arms an expiry
    /// timer closing the connection if delivery does not finish in time
    /// (`beginMediaLimitsDelivery`).
    pub fn begin_delivery(&self, client: &Arc<Client>, revision: u64, timeout: Duration) -> bool {
        if !client.is_authed() || client.session_revoked() || revision == 0 {
            return false;
        }
        let cid = client.id();
        let mut map = self.deliveries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(&cid) else {
            return false;
        };
        if !entry.ready {
            return false;
        }
        if revision <= entry.delivered {
            return false;
        }
        entry.pending = entry.pending.max(revision);
        if entry.timer_abort.is_none() {
            entry.timer_generation = entry.timer_generation.wrapping_add(1);
            let generation = entry.timer_generation;
            let deliveries = Arc::clone(&self.deliveries);
            let client_weak = Arc::downgrade(client);
            let cid_owned = cid.clone();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let jh = handle.spawn(async move {
                    tokio::time::sleep(timeout).await;
                    let should_close = {
                        let mut map = deliveries.lock().unwrap_or_else(|e| e.into_inner());
                        match map.get_mut(&cid_owned) {
                            Some(st) if st.pending != 0 && st.timer_generation == generation => {
                                st.ready = false;
                                st.pending = 0;
                                st.timer_abort = None;
                                true
                            }
                            _ => false,
                        }
                    };
                    if should_close && let Some(c) = client_weak.upgrade() {
                        c.close_connection();
                    }
                });
                entry.timer_abort = Some(jh.abort_handle());
            }
        }
        true
    }

    /// Completes pending media-limits delivery up to `revision`
    /// (`completeMediaLimitsDelivery`).
    pub fn complete_delivery(&self, client_id: &str, revision: u64) {
        let mut map = self.deliveries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get_mut(client_id) else {
            return;
        };
        entry.delivered = entry.delivered.max(revision);
        if revision < entry.pending {
            return;
        }
        entry.pending = 0;
        if let Some(abort) = entry.timer_abort.take() {
            abort.abort();
        }
    }

    /// Cancels media-limits delivery tracking for `client_id`
    /// (`stopMediaLimitsDelivery`).
    pub fn stop_delivery(&self, client_id: &str) {
        let mut map = self.deliveries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut entry) = map.remove(client_id)
            && let Some(abort) = entry.timer_abort.take()
        {
            abort.abort();
        }
    }

    /// Helper used by tests to inspect whether a client still has a pending revision.
    #[must_use]
    pub fn pending_revision(&self, client_id: &str) -> u64 {
        self.deliveries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(client_id)
            .map_or(0, |e| e.pending)
    }
}

/// Converts [`AuthzError`] into [`MediaLimitsError`] when needed.
impl From<AuthzError> for MediaLimitsError {
    fn from(err: AuthzError) -> Self {
        match err {
            AuthzError::RoleInvalid(_) => Self::Invalid,
            other => Self::Unavailable(other.to_string()),
        }
    }
}
