//! Mandatory channel media E2EE enforcement, encrypted voice channel seats,
//! media control acknowledgements, and channel recording notices
//! (port of `media_e2ee.go`, `media_seats.go`, `media_control_ack.go`, and
//! `recording_notice.go`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_netproto::{
    MEDIA_E2EE_CODEC_VERSION, MEDIA_E2EE_REASON_CLIENT_OUTDATED, MEDIA_E2EE_REASON_INVISIBLE,
    MEDIA_E2EE_REASON_KEYLESS_GUEST, MEDIA_E2EE_REASON_PREVIEW, MEDIA_E2EE_REASON_UNAVAILABLE,
    MEDIA_E2EE_VERSION, MSG_MEDIA_CONTROL_SAVED, MediaControlSaved, MediaE2eeChannelFull,
    VideoStreamControl, WebRTCOffer,
};
use serde::Serialize;
use tokio::sync::watch;

use crate::channel_handlers::channel_updated_event_for;
use crate::hub::{Client, DispatchError, EVENT_CHANNEL_UPDATED, TcpServer};
use crate::voice_handlers::MediaRecorderBackend;

/// Broadcast event announcing the device of a session publishing/receiving
/// encrypted channel media (`eventMediaDeviceChanged` in `media_e2ee.go`).
pub const EVENT_MEDIA_DEVICE_CHANGED: &str = "media_device_changed";

/// Maximum concurrent seated encrypted voice members per channel
/// (`MediaE2EEMaxVoice` in `olm_rate.go` / `media_seats.go`).
pub const MEDIA_E2EE_MAX_VOICE: usize = 64;

/// Payload of `media_device_changed` events.
#[derive(Debug, Clone, Serialize)]
pub struct MediaDeviceEvent {
    pub client_id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub media_device: String,
}

/// Configuration controlling mandatory channel media E2EE.
#[derive(Debug, Clone, Default)]
pub struct MediaE2eeConfig {
    pub media_e2ee: bool,
    pub olm_admission_enabled: bool,
    pub olm_directory_available: bool,
}

impl MediaE2eeConfig {
    /// Reports whether channel media must be end-to-end encrypted on this server.
    #[must_use]
    pub fn required(&self) -> bool {
        self.media_e2ee
    }

    /// Reports whether clients can distribute media keys: both the signed device
    /// directory and ratchet admission must be enabled.
    #[must_use]
    pub fn available(&self, server: &TcpServer) -> bool {
        if !self.media_e2ee || !self.olm_admission_enabled {
            return false;
        }
        self.olm_directory_available
            || server
                .deps
                .device_proof
                .as_ref()
                .is_some_and(|dp| dp.olm_directory_available())
    }

    /// Returns the refusal reason for a client WebRTC offer, or `None` when the
    /// offer may proceed (`mediaE2EEOfferRejection` in `media_e2ee.go`).
    #[must_use]
    pub fn offer_rejection(
        &self,
        server: &TcpServer,
        client: &Client,
        msg: &WebRTCOffer,
    ) -> Option<String> {
        if !self.required() {
            return None;
        }
        if !self.available(server) {
            return Some(media_e2ee_error(
                MEDIA_E2EE_REASON_UNAVAILABLE,
                "channel voice is end-to-end encrypted, but this server's secure device directory is disabled",
            ));
        }
        if msg.media_e2ee != MEDIA_E2EE_VERSION {
            return Some(media_e2ee_error(
                MEDIA_E2EE_REASON_CLIENT_OUTDATED,
                "channel voice is end-to-end encrypted; update noXa to join voice",
            ));
        }
        if let Some(state) = server.deps.state.as_ref()
            && let Some(c) = state.get_client(&client.id())
            && c.status == "invisible"
        {
            return Some(media_e2ee_error(
                MEDIA_E2EE_REASON_INVISIBLE,
                "encrypted voice is unavailable while you are invisible; become visible to join voice",
            ));
        }
        if client.device_id().is_empty() {
            if client.unique_id().starts_with("guest:") {
                return Some(media_e2ee_error(
                    MEDIA_E2EE_REASON_KEYLESS_GUEST,
                    "channel voice is end-to-end encrypted; guest sessions without a key identity cannot join voice",
                ));
            }
            return Some(media_e2ee_error(
                MEDIA_E2EE_REASON_UNAVAILABLE,
                "channel voice is end-to-end encrypted; this session has no secure device yet",
            ));
        }
        None
    }

    /// Records and broadcasts the session's media device once its first
    /// encrypted offer is accepted (`announceMediaDevice` in `media_e2ee.go`).
    pub fn announce_media_device(&self, server: &TcpServer, client: &Client) {
        if !self.required() {
            return;
        }
        let Some(state) = server.deps.state.as_ref() else {
            return;
        };
        let device = client.device_id();
        if device.is_empty() || !state.set_media_device(&client.id(), &device) {
            return;
        }
        server.broadcast_event(
            EVENT_MEDIA_DEVICE_CHANGED,
            &MediaDeviceEvent {
                client_id: client.id(),
                media_device: device,
            },
        );
    }

    /// Filters `msg.codecs` to only codecs proven end-to-end encrypted through
    /// the SFU (`mediaE2EECodecs` in `media_e2ee.go`).
    pub fn filter_codecs(&self, msg: &mut VideoStreamControl) {
        if !self.required() {
            return;
        }
        let encrypted_h264 = msg.encrypted_codecs == MEDIA_E2EE_CODEC_VERSION;
        msg.codecs.retain(|codec| {
            codec.eq_ignore_ascii_case("vp8")
                || (codec.eq_ignore_ascii_case("h264") && encrypted_h264)
        });
        msg.hevc_level_id = 0;
    }

    /// Refuses stream controls that would bypass encryption such as plaintext
    /// JPEG previews (`mediaE2EEStreamRejection` in `media_e2ee.go`).
    #[must_use]
    pub fn stream_rejection(&self, msg: &VideoStreamControl) -> Option<String> {
        if !self.required() {
            return None;
        }
        match msg.action.as_str() {
            "preview_upload" | "preview" => Some(media_e2ee_error(
                MEDIA_E2EE_REASON_PREVIEW,
                "stream previews are created locally on each device while media is end-to-end encrypted",
            )),
            _ => None,
        }
    }
}

/// Formats a structured Media E2EE refusal message (`mediaE2EEError`).
#[must_use]
pub fn media_e2ee_error(reason: &str, explanation: &str) -> String {
    format!("{reason}: {explanation}")
}

// --- Encrypted Voice Channel Seats (media_seats.go) ---

/// Identifies one principal/device occupying an encrypted voice seat.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct MediaSeatId {
    pub principal: String,
    pub device: String,
}

#[derive(Debug, Default)]
struct MediaSeatsInner {
    by_channel: HashMap<i64, HashMap<String, MediaSeatId>>,
    by_client: HashMap<String, i64>,
    tokens: HashMap<String, u64>,
    next_token: u64,
}

impl MediaSeatsInner {
    fn others_locked(
        &self,
        ch: i64,
        client: &str,
        id: &MediaSeatId,
        live: Option<&dyn Fn(&str) -> bool>,
    ) -> usize {
        let Some(seats) = self.by_channel.get(&ch) else {
            return 0;
        };
        let mut n = 0usize;
        for (c, sid) in seats {
            let is_dead_same = !id.device.is_empty() && sid == id && live.is_some_and(|f| !f(c));
            if c == client || is_dead_same {
                continue;
            }
            n += 1;
        }
        n
    }

    fn remove_locked(&mut self, client: &str) {
        self.tokens.remove(client);
        let Some(ch) = self.by_client.remove(client) else {
            return;
        };
        if let Some(seats) = self.by_channel.get_mut(&ch) {
            seats.remove(client);
            if seats.is_empty() {
                self.by_channel.remove(&ch);
            }
        }
    }

    fn put_locked(&mut self, ch: i64, client: String, id: MediaSeatId) -> u64 {
        self.remove_locked(&client);
        self.next_token = self.next_token.wrapping_add(1).max(1);
        let token = self.next_token;
        self.by_channel
            .entry(ch)
            .or_default()
            .insert(client.clone(), id);
        self.by_client.insert(client.clone(), ch);
        self.tokens.insert(client, token);
        token
    }

    fn take_locked(
        &mut self,
        ch: i64,
        client: &str,
        id: MediaSeatId,
        limit: usize,
        live: Option<&dyn Fn(&str) -> bool>,
    ) -> Option<(SeatUndoPlan, Vec<String>)> {
        let prev = self.by_client.get(client).copied();
        if prev == Some(ch) {
            if let Some(seats) = self.by_channel.get_mut(&ch) {
                seats.insert(client.to_string(), id);
            }
            return Some((SeatUndoPlan::Noop, Vec::new()));
        }
        if self.others_locked(ch, client, &id, live) >= limit {
            return None;
        }
        let mut replaced = Vec::new();
        if !id.device.is_empty()
            && let Some(seats) = self.by_channel.get(&ch)
        {
            for (c, sid) in seats {
                if c != client && sid == &id && live.is_some_and(|f| !f(c)) {
                    replaced.push(c.clone());
                }
            }
        }
        for c in &replaced {
            self.remove_locked(c);
        }
        let token = self.put_locked(ch, client.to_string(), id.clone());
        let plan = SeatUndoPlan::Restore {
            client: client.to_string(),
            taken_channel: ch,
            previous_channel: prev,
            token,
            id,
        };
        Some((plan, replaced))
    }
}

#[derive(Debug, Clone)]
enum SeatUndoPlan {
    Noop,
    Restore {
        client: String,
        taken_channel: i64,
        previous_channel: Option<i64>,
        token: u64,
        id: MediaSeatId,
    },
}

/// Undo handle returned by [`MediaSeats::take`] / [`MediaSeats::carry`].
/// Does NOT auto-undo on drop; call [`Self::undo`] explicitly when an offer or
/// move fails.
pub struct SeatUndo {
    seats: Option<Arc<Mutex<MediaSeatsInner>>>,
    plan: SeatUndoPlan,
}

impl SeatUndo {
    #[must_use]
    pub fn noop() -> Self {
        Self {
            seats: None,
            plan: SeatUndoPlan::Noop,
        }
    }

    /// Reverts the seat transition if the session is still seated in the
    /// channel this handle took.
    pub fn undo(self) {
        let Some(seats) = self.seats else {
            return;
        };
        let SeatUndoPlan::Restore {
            client,
            taken_channel,
            previous_channel,
            token,
            id,
        } = self.plan
        else {
            return;
        };
        let mut inner = seats.lock().unwrap_or_else(|e| e.into_inner());
        if inner.by_client.get(&client).copied() == Some(taken_channel)
            && inner.tokens.get(&client).copied() == Some(token)
        {
            if let Some(prev) = previous_channel {
                let _ = inner.put_locked(prev, client, id);
            } else {
                inner.remove_locked(&client);
            }
        }
    }
}

/// Bounded per-channel encrypted voice seat tracker (`mediaSeats` in `media_seats.go`).
#[derive(Debug, Clone, Default)]
pub struct MediaSeats {
    inner: Arc<Mutex<MediaSeatsInner>>,
}

impl MediaSeats {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Seats `client` in `ch` unless `ch` already has `limit` other seats.
    /// Dead sessions of the same `(principal, device)` are replaced and
    /// returned so the caller can close their voice peers.
    pub fn take(
        &self,
        ch: i64,
        client: &str,
        id: MediaSeatId,
        limit: usize,
        live: Option<&dyn Fn(&str) -> bool>,
    ) -> Option<(SeatUndo, Vec<String>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (plan, replaced) = inner.take_locked(ch, client, id, limit, live)?;
        Some((
            SeatUndo {
                seats: Some(Arc::clone(&self.inner)),
                plan,
            },
            replaced,
        ))
    }

    /// Moves `client`'s seat to `ch`. A client without a seat but with a
    /// `fallback` media device takes a seat under the cap.
    pub fn carry(
        &self,
        ch: i64,
        client: &str,
        fallback: Option<MediaSeatId>,
        limit: usize,
        live: Option<&dyn Fn(&str) -> bool>,
    ) -> Option<(SeatUndo, Vec<String>)> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&prev) = inner.by_client.get(client) {
            let id = inner
                .by_channel
                .get(&prev)
                .and_then(|m| m.get(client))
                .cloned()
                .unwrap_or_default();
            let (plan, replaced) = inner.take_locked(ch, client, id, limit, live)?;
            return Some((
                SeatUndo {
                    seats: Some(Arc::clone(&self.inner)),
                    plan,
                },
                replaced,
            ));
        }
        if let Some(fb) = fallback {
            let (plan, replaced) = inner.take_locked(ch, client, fb, limit, live)?;
            return Some((
                SeatUndo {
                    seats: Some(Arc::clone(&self.inner)),
                    plan,
                },
                replaced,
            ));
        }
        Some((SeatUndo::noop(), Vec::new()))
    }

    /// Parks a seated client into channel `0` (left channel, voice peer still open).
    pub fn park(&self, client: &str) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&ch) = inner.by_client.get(client)
            && ch != 0
            && let Some(id) = inner
                .by_channel
                .get(&ch)
                .and_then(|m| m.get(client))
                .cloned()
        {
            inner.put_locked(0, client.to_string(), id);
        }
    }

    /// Parks `client` only while it is still seated in `ch`.
    pub fn park_from(&self, client: &str, ch: i64) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if ch != 0
            && inner.by_client.get(client).copied() == Some(ch)
            && let Some(id) = inner
                .by_channel
                .get(&ch)
                .and_then(|m| m.get(client))
                .cloned()
        {
            inner.put_locked(0, client.to_string(), id);
        }
    }

    /// Releases any seat held by `client`.
    pub fn release(&self, client: &str) {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove_locked(client);
    }

    /// Returns the channel `client` is seated in, or `0` if none.
    #[must_use]
    pub fn seat(&self, client: &str) -> i64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_client
            .get(client)
            .copied()
            .unwrap_or(0)
    }

    /// Counts seats in `ch` not held by `client`.
    #[must_use]
    pub fn others(&self, ch: i64, client: &str) -> usize {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(seats) = inner.by_channel.get(&ch) else {
            return 0;
        };
        let mut n = seats.len();
        if seats.contains_key(client) {
            n -= 1;
        }
        n
    }

    /// Reports whether `id` is currently a live registered authenticated session.
    #[must_use]
    pub fn media_session_live(server: &TcpServer, id: &str) -> bool {
        server
            .client_by_id(id)
            .is_some_and(|c| c.needs_disconnect_cleanup() && !c.session_revoked())
    }

    /// Ends the channel voice of dead sessions whose seat was replaced.
    pub fn end_replaced_voice(
        server: &TcpServer,
        voice: Option<&dyn crate::voice_handlers::MediaVoiceBackend>,
        ids: &[String],
    ) {
        for id in ids {
            if let Some(v) = voice {
                v.close_peer(id);
            }
            if let Some(v) = server.deps.voice.as_ref() {
                let _ = v.close_peer(id);
            }
            if let Some(state) = server.deps.state.as_ref()
                && state.set_media_device(id, "")
            {
                server.broadcast_event(
                    EVENT_MEDIA_DEVICE_CHANGED,
                    &MediaDeviceEvent {
                        client_id: id.clone(),
                        media_device: String::new(),
                    },
                );
            }
        }
    }

    /// Seats `client` in `channel` for an encrypted offer (`takeMediaSeat`).
    pub fn take_media_seat(
        &self,
        e2ee: &MediaE2eeConfig,
        server: &TcpServer,
        voice: Option<&dyn crate::voice_handlers::MediaVoiceBackend>,
        client: &Client,
        channel: i64,
    ) -> Option<SeatUndo> {
        if !e2ee.required() || channel <= 0 {
            return Some(SeatUndo::noop());
        }
        let live = |id: &str| Self::media_session_live(server, id);
        let (undo, replaced) = self.take(
            channel,
            &client.id(),
            MediaSeatId {
                principal: client.unique_id(),
                device: client.device_id(),
            },
            MEDIA_E2EE_MAX_VOICE,
            Some(&live),
        )?;
        Self::end_replaced_voice(server, voice, &replaced);
        Some(undo)
    }

    /// Moves a session's seat with a channel move (`carryMediaSeat`).
    pub fn carry_media_seat(
        &self,
        e2ee: &MediaE2eeConfig,
        server: &TcpServer,
        voice: Option<&dyn crate::voice_handlers::MediaVoiceBackend>,
        client_id: &str,
        channel: i64,
    ) -> Result<SeatUndo, MediaE2eeChannelFull> {
        if !e2ee.required() {
            return Ok(SeatUndo::noop());
        }
        if channel <= 0 {
            self.park(client_id);
            return Ok(SeatUndo::noop());
        }
        let fallback = server.deps.state.as_ref().and_then(|st| {
            let c = st.get_client(client_id)?;
            if c.media_device.is_empty() {
                return None;
            }
            if let Some(session) = server.client_by_id(client_id) {
                Some(MediaSeatId {
                    principal: session.unique_id(),
                    device: session.device_id(),
                })
            } else {
                Some(MediaSeatId {
                    principal: c.unique_id,
                    device: c.media_device,
                })
            }
        });
        let live = |id: &str| Self::media_session_live(server, id);
        let Some((undo, replaced)) = self.carry(
            channel,
            client_id,
            fallback,
            MEDIA_E2EE_MAX_VOICE,
            Some(&live),
        ) else {
            return Err(MediaE2eeChannelFull);
        };
        Self::end_replaced_voice(server, voice, &replaced);
        Ok(undo)
    }
}

// --- Media Control Acknowledgements (media_control_ack.go) ---

/// Sends `MsgMediaControlSaved` when the client requested an acknowledgement.
pub async fn acknowledge_media_control(
    server: &TcpServer,
    client: &Client,
    requested: bool,
    mut saved: MediaControlSaved,
) -> Result<(), DispatchError> {
    if !requested {
        return Ok(());
    }
    saved.client_id = client.id();
    server
        .write_committed_reply(client, MSG_MEDIA_CONTROL_SAVED, &saved)
        .await
}

// --- Recording Notices (recording_notice.go) ---

/// Broadcasts `channel_updated` with the channel's current fields (including
/// hierarchy `parent_id` and `order_index`) (`BroadcastChannelUpdated` in
/// `handlers_channels.go`).
pub fn broadcast_channel_updated(server: &TcpServer, channel_id: i64) {
    let Some(state) = server.deps.state.as_ref() else {
        return;
    };
    let Some(ch) = state.get_channel(channel_id) else {
        return;
    };
    server.broadcast_event(EVENT_CHANNEL_UPDATED, &channel_updated_event_for(&ch));
}

#[derive(Debug)]
pub struct RecordingNotice {
    pub actor: String,
    stop_actor: Mutex<String>,
}

impl RecordingNotice {
    fn new(actor: String) -> Arc<Self> {
        Arc::new(Self {
            actor,
            stop_actor: Mutex::new(String::new()),
        })
    }

    pub fn set_stop_actor(&self, actor: String) {
        *self.stop_actor.lock().unwrap_or_else(|e| e.into_inner()) = actor;
    }

    #[must_use]
    pub fn stop_actor(&self) -> String {
        self.stop_actor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Manages active channel recording notices, owners, and completion watchers
/// (`recording_notice.go`).
pub struct RecordingNoticeManager {
    recording_mu: Arc<tokio::sync::Mutex<()>>,
    notices: Arc<Mutex<HashMap<i64, Arc<RecordingNotice>>>>,
    owners: Arc<Mutex<HashMap<i64, i64>>>,
    revoked: Arc<Mutex<HashSet<i64>>>,
    stop_tx: watch::Sender<bool>,
    watchers: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl Default for RecordingNoticeManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RecordingNoticeManager {
    #[must_use]
    pub fn new() -> Self {
        let (stop_tx, _) = watch::channel(false);
        Self {
            recording_mu: Arc::new(tokio::sync::Mutex::new(())),
            notices: Arc::new(Mutex::new(HashMap::new())),
            owners: Arc::new(Mutex::new(HashMap::new())),
            revoked: Arc::new(Mutex::new(HashSet::new())),
            stop_tx,
            watchers: Arc::new(Mutex::new(Vec::new())),
        }
    }

    #[must_use]
    pub fn lock_handle(&self) -> &Arc<tokio::sync::Mutex<()>> {
        &self.recording_mu
    }

    pub fn set_owner(&self, channel_id: i64, owner_user_id: i64) {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(channel_id, owner_user_id);
        self.revoked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&channel_id);
    }

    #[must_use]
    pub fn owner(&self, channel_id: i64) -> Option<i64> {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&channel_id)
            .copied()
    }

    pub fn set_stop_actor(&self, channel_id: i64, actor: String) {
        if let Some(notice) = self
            .notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&channel_id)
            .cloned()
        {
            notice.set_stop_actor(actor);
        }
    }

    pub fn mark_revoked(&self, channel_id: i64) {
        self.revoked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(channel_id);
    }

    #[must_use]
    pub fn is_revoked(&self, channel_id: i64) -> bool {
        self.revoked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&channel_id)
    }

    pub fn clear_owner(&self, channel_id: i64) {
        self.owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&channel_id);
        self.revoked
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&channel_id);
    }

    #[must_use]
    pub fn has_active_notice(&self, channel_id: i64) -> bool {
        self.notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&channel_id)
    }

    /// Signals shutdown to any background recording-completion watchers.
    pub fn signal_shutdown(&self) {
        let _ = self.stop_tx.send_replace(true);
    }

    /// Waits for all spawned recording-completion watchers to finish within
    /// `budget` so shutdown does not drop in-flight `recording_cleanup_incomplete`
    /// audits.
    pub async fn drain_watchers(&self, budget: Duration) {
        let handles = {
            let mut list = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *list)
        };
        if handles.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(budget, async {
            for h in handles {
                let _ = h.await;
            }
        })
        .await;
    }

    /// Reconciles active channel recordings against an updated policy
    /// evaluator (`reconcileRoleMedia` in `role_media_reconcile.go`): any
    /// recording whose owner lost `RECORD_CHANNEL` is marked revoked, stopped
    /// via `recorder` (or `server.deps.recorder`), finalized, and cleared.
    pub async fn reconcile_revoked_owners(
        &self,
        server: &TcpServer,
        recorder: Option<&Arc<dyn MediaRecorderBackend>>,
        eval: &noxa_authorization::RoleEvaluator,
    ) {
        let snapshot: Vec<(i64, i64)> = self
            .owners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(&ch, &uid)| (ch, uid))
            .collect();
        for (channel_id, owner_uid) in snapshot {
            if eval
                .evaluate(
                    owner_uid,
                    channel_id,
                    &noxa_authorization::Capability::RECORD_CHANNEL,
                )
                .allowed
            {
                continue;
            }
            self.mark_revoked(channel_id);
            let stop_res = if let Some(rec) = recorder {
                rec.stop(channel_id)
            } else if let Some(rec) = server.deps.recorder.as_ref() {
                rec.stop(channel_id)
            } else {
                Ok(())
            };
            let stopped = match stop_res {
                Ok(()) => true,
                Err(crate::deps::BackendError::NotFound) => true,
                Err(err) => {
                    let lower = err.to_string().to_ascii_lowercase();
                    lower.contains("not recording") || lower.contains("not being recorded")
                }
            };
            if stopped {
                let _guard = self.recording_mu.lock().await;
                // Re-verify owner still matches before finalizing in case a new
                // authorized owner started a fresh recording concurrently.
                if self.owner(channel_id) == Some(owner_uid) {
                    self.set_stop_actor(channel_id, "system".to_string());
                    self.finish_notice(server, channel_id, None).await;
                    self.clear_owner(channel_id);
                }
            }
        }
    }

    /// Starts a recording notice for `channel_id`. Caller must hold
    /// [`Self::lock_handle`]. If `done_rx` is provided, spawns a watcher task
    /// that finalizes the notice when capture ends or audits incomplete cleanup
    /// on shutdown (`startRecordingNotice` in `recording_notice.go`).
    pub async fn start_notice(
        &self,
        server: &Arc<TcpServer>,
        channel_id: i64,
        actor: String,
        done_rx: Option<tokio::sync::oneshot::Receiver<()>>,
    ) {
        self.finish_notice(server, channel_id, None).await;
        let notice = RecordingNotice::new(actor.clone());
        self.notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(channel_id, Arc::clone(&notice));
        self.publish_notice(server, channel_id, &actor, true).await;

        if let Some(mut done) = done_rx {
            let mut stop_rx = self.stop_tx.subscribe();
            let srv = Arc::clone(server);
            let recording_mu = Arc::clone(&self.recording_mu);
            let notices = Arc::clone(&self.notices);
            let owners = Arc::clone(&self.owners);
            let revoked = Arc::clone(&self.revoked);
            let handle = tokio::spawn(async move {
                let completed = tokio::select! {
                    _ = &mut done => true,
                    _ = stop_rx.wait_for(|&s| s) => !matches!(
                        done.try_recv(),
                        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
                    ),
                };
                if !completed {
                    if let Some(audit) = srv.deps.audit.as_ref() {
                        let target = channel_id.to_string();
                        let _ = tokio::time::timeout(
                            Duration::from_secs(3),
                            audit.audit_scoped(
                                "system",
                                "recording_cleanup_incomplete",
                                &target,
                                "capture completion was not confirmed at shutdown",
                                &[channel_id],
                            ),
                        )
                        .await;
                    }
                    return;
                }
                let _guard = recording_mu.lock().await;
                finish_notice_inner(&srv, &notices, &owners, &revoked, channel_id, Some(&notice))
                    .await;
            });
            let mut list = self.watchers.lock().unwrap_or_else(|e| e.into_inner());
            list.retain(|h| !h.is_finished());
            list.push(handle);
        }
    }

    /// Finalizes the active recording notice for `channel_id`. A completion for
    /// an older capture (`expected`) never clears a restarted capture
    /// (`finishRecordingNotice` in `recording_notice.go`). Caller must hold
    /// [`Self::lock_handle`].
    pub async fn finish_notice(
        &self,
        server: &TcpServer,
        channel_id: i64,
        expected: Option<&Arc<RecordingNotice>>,
    ) {
        finish_notice_inner(
            server,
            &self.notices,
            &self.owners,
            &self.revoked,
            channel_id,
            expected,
        )
        .await;
    }

    async fn publish_notice(&self, server: &TcpServer, channel_id: i64, actor: &str, active: bool) {
        publish_notice_inner(server, channel_id, actor, active).await;
    }
}

async fn finish_notice_inner(
    server: &TcpServer,
    notices: &Mutex<HashMap<i64, Arc<RecordingNotice>>>,
    owners: &Mutex<HashMap<i64, i64>>,
    revoked: &Mutex<HashSet<i64>>,
    channel_id: i64,
    expected: Option<&Arc<RecordingNotice>>,
) {
    let removed = {
        let mut map = notices.lock().unwrap_or_else(|e| e.into_inner());
        match map.get(&channel_id) {
            Some(cur) if expected.is_none_or(|exp| Arc::ptr_eq(cur, exp)) => {
                map.remove(&channel_id)
            }
            _ => None,
        }
    };
    let Some(notice) = removed else {
        return;
    };
    owners
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&channel_id);
    revoked
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&channel_id);
    let stop_actor = notice.stop_actor();
    let actor = if stop_actor.is_empty() {
        "system"
    } else {
        &stop_actor
    };
    publish_notice_inner(server, channel_id, actor, false).await;
}

async fn publish_notice_inner(server: &TcpServer, channel_id: i64, actor: &str, active: bool) {
    let Some(state) = server.deps.state.as_ref() else {
        return;
    };
    state.set_channel_recording(channel_id, active);
    let action = if active {
        "recording_start"
    } else {
        "recording_stop"
    };
    if let Some(audit) = server.deps.audit.as_ref() {
        let target = channel_id.to_string();
        let _ = tokio::time::timeout(
            Duration::from_secs(3),
            audit.audit_scoped(actor, action, &target, "", &[channel_id]),
        )
        .await;
    }
    broadcast_channel_updated(server, channel_id);
}
