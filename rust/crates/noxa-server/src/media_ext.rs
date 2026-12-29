//! [`MediaExtension`] implementing [`ExtensionDispatcher`] for Phase 6 Wave 6D
//! (Voice, Video, Media E2EE, Media Limits, Video Streams, Diagnostics, Managed
//! Relay, and Private Calls).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use noxa_authorization::RoleEvaluator;
use noxa_netproto::{
    AuthResponse, CAPABILITY_AUDIO_STATE, CAPABILITY_MANAGED_RELAY, CAPABILITY_MEDIA_E2EE,
    CAPABILITY_NATIVE_MEDIA_PEER, CAPABILITY_STREAM_CODEC, CAPABILITY_STREAM_CODEC_REFRESH,
    CAPABILITY_STREAM_DIAGNOSTICS, CAPABILITY_STREAM_HEVC, CAPABILITY_STREAM_RECEIVER_RECOVERY,
    CAPABILITY_STREAM_SOURCE_QUALITY, CAPABILITY_STREAM_VIDEO_QUALITY, CAPABILITY_VOICE_TELEMETRY,
    Frame, MSG_AUDIO_STATE_SET, MSG_CALL_REQUEST, MSG_ICE_CANDIDATE, MSG_MEDIA_LIMITS_SET,
    MSG_POSITION_UPDATE, MSG_PRIORITY_SPEAKER, MSG_RECORDING_CONTROL, MSG_RELAY_REQUEST,
    MSG_SCREEN_SHARE, MSG_VIDEO_QUALITY, MSG_VIDEO_STREAM_CONTROL, MSG_VOICE_QUEUE_REQUEST,
    MSG_VOICE_TELEMETRY, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MSG_WHISPER_SET, MessageType,
};

use crate::deps::ExtensionDispatcher;
use crate::hub::{Client, DispatchError, TcpServer};
use crate::media_e2ee::{MediaE2eeConfig, MediaSeats, RecordingNoticeManager};
use crate::media_limits::{MEDIA_LIMITS_NOTIFICATION, MediaLimitsCommitter, MediaLimitsManager};
use crate::private_calls::{
    EVENT_PRIVATE_CALL_SIGNAL, PrivateCallStore, PrivateCallsManager, PushNotifyHook,
};
use crate::relay_handlers::{RelayState, handle_relay};
use crate::video_streams::{
    EVENT_STREAM_UPLOAD_CHANGED, EVENT_STREAM_WATCH_STARTED, handle_video_stream_control,
};
use crate::voice_handlers::{
    ChannelLifecycleBackend, MediaRecorderBackend, MediaVoiceBackend, VoiceState,
    handle_audio_state_set, handle_ice_candidate, handle_position_update, handle_priority_speaker,
    handle_recording_control, handle_screen_share, handle_video_quality, handle_voice_queue,
    handle_voice_telemetry, handle_webrtc_answer, handle_webrtc_offer, handle_whisper_set,
    refresh_role_publishers, write_voice_signal,
};

/// Builder / configuration for [`MediaExtension`].
#[derive(Default)]
pub struct MediaExtensionBuilder {
    pub voice: Option<Arc<dyn MediaVoiceBackend>>,
    pub recorder: Option<Arc<dyn MediaRecorderBackend>>,
    pub channel_lifecycle: Option<Arc<dyn ChannelLifecycleBackend>>,
    pub limits_committer: Option<Arc<dyn MediaLimitsCommitter>>,
    pub private_call_store: Option<Arc<dyn PrivateCallStore>>,
    pub push_hook: Option<Arc<dyn PushNotifyHook>>,
    pub e2ee: MediaE2eeConfig,
    pub private_calls: Option<PrivateCallsManager>,
}

impl MediaExtensionBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn build(self) -> Arc<MediaExtension> {
        Arc::new(MediaExtension {
            voice: self.voice,
            recorder: self.recorder,
            channel_lifecycle: self.channel_lifecycle,
            limits_committer: self.limits_committer,
            private_call_store: self.private_call_store,
            push_hook: self.push_hook,
            e2ee: self.e2ee,
            seats: MediaSeats::new(),
            media_limits: MediaLimitsManager::new(),
            recordings: RecordingNoticeManager::new(),
            voice_state: Arc::new(VoiceState::new()),
            voice_handlers_installed: Mutex::new(false),
            relay_state: RelayState::new(),
            private_calls: self.private_calls.unwrap_or_default(),
        })
    }
}

/// Complete Phase 6 Wave 6D control-channel extension dispatcher.
pub struct MediaExtension {
    voice: Option<Arc<dyn MediaVoiceBackend>>,
    recorder: Option<Arc<dyn MediaRecorderBackend>>,
    channel_lifecycle: Option<Arc<dyn ChannelLifecycleBackend>>,
    limits_committer: Option<Arc<dyn MediaLimitsCommitter>>,
    private_call_store: Option<Arc<dyn PrivateCallStore>>,
    push_hook: Option<Arc<dyn PushNotifyHook>>,
    e2ee: MediaE2eeConfig,
    seats: MediaSeats,
    media_limits: MediaLimitsManager,
    recordings: RecordingNoticeManager,
    voice_state: Arc<VoiceState>,
    voice_handlers_installed: Mutex<bool>,
    relay_state: RelayState,
    private_calls: PrivateCallsManager,
}

impl MediaExtension {
    #[must_use]
    pub fn builder() -> MediaExtensionBuilder {
        MediaExtensionBuilder::new()
    }

    #[must_use]
    pub fn voice(&self) -> Option<&Arc<dyn MediaVoiceBackend>> {
        self.voice.as_ref()
    }

    #[must_use]
    pub fn e2ee(&self) -> &MediaE2eeConfig {
        &self.e2ee
    }

    #[must_use]
    pub fn seats(&self) -> &MediaSeats {
        &self.seats
    }

    #[must_use]
    pub fn media_limits(&self) -> &MediaLimitsManager {
        &self.media_limits
    }

    #[must_use]
    pub fn recordings(&self) -> &RecordingNoticeManager {
        &self.recordings
    }

    #[must_use]
    pub fn voice_state(&self) -> &VoiceState {
        self.voice_state.as_ref()
    }

    /// Installs the router's `can_talk`, `on_speaking_changed`, and
    /// `can_publish_video` authorization callbacks on the voice backend
    /// (`deps.Voice.SetHandlers(s.canTalk, s.onSpeakingChanged)` in `tcp.go`).
    /// Safe to call at startup and idempotently invoked before accepting any
    /// WebRTC offer so microphone/video packets never bypass role checks.
    pub fn install_voice_handlers(&self, server: &Arc<TcpServer>) {
        let Some(voice) = self.voice.as_ref() else {
            return;
        };
        let mut installed = self
            .voice_handlers_installed
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *installed {
            return;
        }
        let srv_talk = Arc::downgrade(server);
        let vs_talk = Arc::clone(&self.voice_state);
        let can_talk: noxa_webrtc::CanTalkFn = Arc::new(move |cid: &str| {
            srv_talk
                .upgrade()
                .is_some_and(|srv| vs_talk.can_talk(&srv, cid))
        });

        let srv_speak = Arc::downgrade(server);
        let vs_speak = Arc::clone(&self.voice_state);
        let voice_weak = Arc::downgrade(voice);
        let on_speaking: noxa_webrtc::OnSpeakingFn = Arc::new(move |cid: &str, speaking: bool| {
            if let Some(srv) = srv_speak.upgrade() {
                let v = voice_weak.upgrade();
                vs_speak.on_speaking_changed(&srv, v.as_deref(), cid, speaking);
            }
        });

        let srv_video = Arc::downgrade(server);
        let vs_video = Arc::clone(&self.voice_state);
        let can_video: noxa_webrtc::CanVideoFn = Arc::new(move |cid: &str| {
            srv_video
                .upgrade()
                .is_some_and(|srv| vs_video.can_publish_video(&srv, cid))
        });

        let srv_peer = Arc::downgrade(server);
        let vs_peer = Arc::clone(&self.voice_state);
        let peer_state_cb: noxa_webrtc::PeerConnectedCallback =
            Arc::new(move |cid: &str, connected: bool| {
                if let Some(srv) = srv_peer.upgrade() {
                    vs_peer.connecting.on_peer_state(&srv, cid, connected);
                }
            });

        let srv_offer = Arc::downgrade(server);
        let rt_handle = tokio::runtime::Handle::try_current().ok();
        let offer_sender: noxa_webrtc::OfferSenderFn =
            Arc::new(move |cid: &str, sdp: &str| -> Result<(), String> {
                let Some(srv) = srv_offer.upgrade() else {
                    return Err("server shut down".to_string());
                };
                let Some(client) = srv.client_by_id(cid) else {
                    return Err("client disconnected".to_string());
                };
                if !client.is_authed() || client.is_closed() {
                    return Err("client unavailable".to_string());
                }
                let handle = tokio::runtime::Handle::try_current()
                    .ok()
                    .or_else(|| rt_handle.clone())
                    .ok_or_else(|| "async runtime unavailable".to_string())?;
                let offer = noxa_netproto::WebRTCOffer {
                    sdp: sdp.to_string(),
                    ..Default::default()
                };
                handle.spawn(async move {
                    if let Err(err) =
                        write_voice_signal(&srv, &client, MSG_WEBRTC_OFFER, &offer).await
                    {
                        tracing::debug!(
                            client_id = %client.id(),
                            error = %err,
                            "renegotiation offer write failed"
                        );
                    }
                });
                Ok(())
            });

        voice.set_handlers(Some(can_talk), Some(on_speaking));
        voice.set_video_handlers(Some(can_video));
        voice.set_offer_sender(Some(offer_sender));
        voice.set_peer_state_handler(peer_state_cb);
        if let Ok(eval) = server.role_evaluator() {
            refresh_role_publishers(
                server,
                voice.as_ref(),
                &self.voice_state.publisher_guard_mu,
                &eval,
            );
        }
        *installed = true;
    }

    #[must_use]
    pub fn relay_state(&self) -> &RelayState {
        &self.relay_state
    }

    #[must_use]
    pub fn private_calls(&self) -> &PrivateCallsManager {
        &self.private_calls
    }

    /// Dispatches a Wave 6D frame when an `Arc<TcpServer>` handle is available
    /// (needed for background timers like recording watchers, ICE trickle
    /// callbacks, and private call expiry).
    pub async fn dispatch_arc(
        &self,
        server: &Arc<TcpServer>,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        match msg_type {
            MSG_WEBRTC_OFFER => {
                self.install_voice_handlers(server);
                handle_webrtc_offer(
                    server,
                    self.voice.as_ref(),
                    &self.voice_state,
                    &self.e2ee,
                    &self.seats,
                    client,
                    msg_type,
                    frame,
                )
                .await?;
                Ok(true)
            }
            MSG_WEBRTC_ANSWER => {
                handle_webrtc_answer(server, self.voice.as_deref(), client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ICE_CANDIDATE => {
                handle_ice_candidate(server, self.voice.as_deref(), client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_WHISPER_SET => {
                handle_whisper_set(
                    server,
                    self.voice.as_deref(),
                    &self.voice_state,
                    &self.e2ee,
                    client,
                    msg_type,
                    frame,
                )
                .await?;
                Ok(true)
            }
            MSG_POSITION_UPDATE => {
                handle_position_update(server, &self.voice_state, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_PRIORITY_SPEAKER => {
                handle_priority_speaker(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_SCREEN_SHARE => {
                handle_screen_share(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_VIDEO_QUALITY => {
                handle_video_quality(server, self.voice.as_deref(), client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_RECORDING_CONTROL => {
                handle_recording_control(
                    server,
                    self.voice.is_some() || server.deps.voice.is_some(),
                    self.recorder.as_ref(),
                    self.channel_lifecycle.as_ref(),
                    &self.recordings,
                    &self.e2ee,
                    client,
                    msg_type,
                    frame,
                )
                .await?;
                Ok(true)
            }
            MSG_VIDEO_STREAM_CONTROL => {
                handle_video_stream_control(
                    server,
                    self.voice.as_deref(),
                    &self.e2ee,
                    client,
                    msg_type,
                    frame,
                )
                .await?;
                Ok(true)
            }
            MSG_AUDIO_STATE_SET => {
                handle_audio_state_set(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_VOICE_TELEMETRY => {
                handle_voice_telemetry(server, &self.voice_state, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_VOICE_QUEUE_REQUEST => {
                handle_voice_queue(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_MEDIA_LIMITS_SET => {
                self.media_limits
                    .handle_media_limits_set(
                        server,
                        self.limits_committer.as_ref(),
                        client,
                        msg_type,
                        frame,
                    )
                    .await?;
                Ok(true)
            }
            MSG_RELAY_REQUEST => {
                handle_relay(server, &self.relay_state, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_CALL_REQUEST => {
                self.private_calls
                    .handle_private_call(
                        server,
                        self.private_call_store.as_ref(),
                        self.push_hook.as_ref(),
                        client,
                        msg_type,
                        frame,
                    )
                    .await?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Cleans up all Wave 6D state owned by `client_id` on disconnect.
    pub async fn on_client_disconnect(&self, server: &Arc<TcpServer>, client_id: &str) {
        self.seats.release(client_id);
        self.media_limits.stop_delivery(client_id);
        self.voice_state.remove_client(client_id);
        self.relay_state.remove_client(client_id);
        self.private_calls
            .disconnect_client(
                server,
                self.private_call_store.as_ref(),
                self.push_hook.as_ref(),
                client_id,
            )
            .await;
        if let Some(voice) = self.voice.as_ref() {
            voice.close_peer(client_id);
        }
    }
}

#[async_trait]
impl ExtensionDispatcher for MediaExtension {
    async fn dispatch(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        msg_type: MessageType,
        frame: &Frame,
    ) -> Result<bool, DispatchError> {
        // Recover `Arc<TcpServer>` when dispatching via `&TcpServer` if needed
        // for handlers that spawn timers; non-spawning handlers operate directly
        // on `&TcpServer`.
        match msg_type {
            MSG_WEBRTC_ANSWER => {
                handle_webrtc_answer(server, self.voice.as_deref(), client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_ICE_CANDIDATE => {
                handle_ice_candidate(server, self.voice.as_deref(), client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_WHISPER_SET => {
                handle_whisper_set(
                    server,
                    self.voice.as_deref(),
                    &self.voice_state,
                    &self.e2ee,
                    client,
                    msg_type,
                    frame,
                )
                .await?;
                Ok(true)
            }
            MSG_POSITION_UPDATE => {
                handle_position_update(server, &self.voice_state, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_PRIORITY_SPEAKER => {
                handle_priority_speaker(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_SCREEN_SHARE => {
                handle_screen_share(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_VIDEO_QUALITY => {
                handle_video_quality(server, self.voice.as_deref(), client, msg_type, frame)
                    .await?;
                Ok(true)
            }
            MSG_VIDEO_STREAM_CONTROL => {
                handle_video_stream_control(
                    server,
                    self.voice.as_deref(),
                    &self.e2ee,
                    client,
                    msg_type,
                    frame,
                )
                .await?;
                Ok(true)
            }
            MSG_AUDIO_STATE_SET => {
                handle_audio_state_set(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_VOICE_TELEMETRY => {
                handle_voice_telemetry(server, &self.voice_state, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_VOICE_QUEUE_REQUEST => {
                handle_voice_queue(server, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_MEDIA_LIMITS_SET => {
                self.media_limits
                    .handle_media_limits_set(
                        server,
                        self.limits_committer.as_ref(),
                        client,
                        msg_type,
                        frame,
                    )
                    .await?;
                Ok(true)
            }
            MSG_RELAY_REQUEST => {
                handle_relay(server, &self.relay_state, client, msg_type, frame).await?;
                Ok(true)
            }
            MSG_WEBRTC_OFFER | MSG_RECORDING_CONTROL | MSG_CALL_REQUEST => {
                if let Some(arc_server) = server.self_arc() {
                    self.dispatch_arc(&arc_server, client, msg_type, frame)
                        .await
                } else {
                    Err(DispatchError::Protocol(
                        "server Arc handle unavailable for media dispatch".to_string(),
                    ))
                }
            }
            _ => Ok(false),
        }
    }

    fn capabilities(&self, server: &TcpServer) -> Vec<&'static str> {
        let mut caps = vec![CAPABILITY_AUDIO_STATE, CAPABILITY_VOICE_TELEMETRY];
        if let Some(voice) = self.voice.as_ref() {
            caps.push(CAPABILITY_STREAM_VIDEO_QUALITY);
            if voice.supports_stream_diagnostics() {
                caps.push(CAPABILITY_STREAM_DIAGNOSTICS);
            }
            if voice.supports_source_quality() {
                caps.push(CAPABILITY_STREAM_SOURCE_QUALITY);
            }
            if voice.supports_single_codec() {
                caps.push(CAPABILITY_STREAM_CODEC);
            }
            if voice.supports_hevc() {
                if !self.e2ee.required() {
                    caps.push(CAPABILITY_STREAM_HEVC);
                }
                caps.push(CAPABILITY_STREAM_CODEC_REFRESH);
            }
            if voice.supports_receiver_recovery() {
                caps.push(CAPABILITY_STREAM_RECEIVER_RECOVERY);
            }
            if voice.supports_native_peer() {
                caps.push(CAPABILITY_NATIVE_MEDIA_PEER);
            }
        }
        if self.e2ee.available(server) {
            caps.push(CAPABILITY_MEDIA_E2EE);
        }
        if server.deps.relay.is_some() {
            caps.push(CAPABILITY_MANAGED_RELAY);
        }
        caps
    }

    async fn intercept_broadcast(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        payload: &[u8],
    ) -> Result<bool, DispatchError> {
        if payload == MEDIA_LIMITS_NOTIFICATION.as_bytes() {
            self.media_limits
                .write_current_media_limits(server, client)
                .await?;
            return Ok(true);
        }
        Ok(false)
    }

    async fn write_auth_response(
        &self,
        server: &TcpServer,
        client: &Arc<Client>,
        resp: &mut AuthResponse,
    ) -> Result<bool, DispatchError> {
        self.media_limits
            .write_authentication_response_mut(server, client, resp)
            .await?;
        Ok(true)
    }

    async fn filter_role_event(
        &self,
        server: &TcpServer,
        client: &Client,
        kind: &str,
        data: &[u8],
        _evaluator: &RoleEvaluator,
    ) -> Option<bool> {
        match kind {
            EVENT_PRIVATE_CALL_SIGNAL => Some(
                self.private_calls
                    .allow_call_signal(server, client, data)
                    .await,
            ),
            EVENT_STREAM_WATCH_STARTED | EVENT_STREAM_UPLOAD_CHANGED => {
                #[derive(serde::Deserialize)]
                struct StreamHint {
                    #[serde(default)]
                    publisher_id: String,
                    #[serde(default)]
                    slot: String,
                    #[serde(default)]
                    generation: serde_json::Value,
                }
                let Ok(ev) = serde_json::from_slice::<StreamHint>(data) else {
                    return Some(false);
                };
                let generation = match &ev.generation {
                    serde_json::Value::String(s) => s.parse::<u64>().ok(),
                    serde_json::Value::Number(n) => n.as_u64(),
                    _ => None,
                };
                let Some(generation) = generation else {
                    return Some(false);
                };
                let cid = client.id();
                if ev.publisher_id != cid {
                    return Some(false);
                }
                let Some(voice) = self.voice.as_ref() else {
                    return Some(false);
                };
                let current = voice.video_publications(&cid).into_iter().any(|stream| {
                    stream.publisher_id == cid
                        && stream.slot == ev.slot
                        && stream.generation == generation
                        && (kind != EVENT_STREAM_UPLOAD_CHANGED || stream.quality_mode == "source")
                });
                Some(current)
            }
            _ => None,
        }
    }

    async fn on_disconnect(&self, server: &Arc<TcpServer>, client: &Arc<Client>) {
        self.on_client_disconnect(server, &client.id()).await;
    }

    fn carry_media_seat(
        &self,
        server: &TcpServer,
        client_id: &str,
        channel_id: i64,
    ) -> Option<Result<crate::media_e2ee::SeatUndo, noxa_netproto::MediaE2eeChannelFull>> {
        Some(self.seats.carry_media_seat(
            &self.e2ee,
            server,
            self.voice.as_deref(),
            client_id,
            channel_id,
        ))
    }

    fn park_media_seat(&self, client_id: &str) {
        self.seats.park(client_id);
    }

    fn park_media_seat_from(&self, client_id: &str, channel_id: i64) {
        self.seats.park_from(client_id, channel_id);
    }

    fn release_media_seat(&self, client_id: &str) {
        self.seats.release(client_id);
    }

    async fn on_conversation_member_removed(
        &self,
        server: &Arc<TcpServer>,
        conversation_id: &str,
        unique_id: &str,
    ) {
        self.private_calls
            .remove_conversation_caller(
                server,
                self.private_call_store.as_ref(),
                self.push_hook.as_ref(),
                conversation_id,
                unique_id,
            )
            .await;
    }

    fn on_shutdown(&self) {
        self.recordings.signal_shutdown();
    }

    async fn on_shutdown_drain(&self, budget: Duration) {
        self.recordings.drain_watchers(budget).await;
    }

    fn decorate_snapshot(&self, snapshot: &mut noxa_broadcast::TreeSnapshot) {
        self.voice_state.connecting.decorate(snapshot);
    }

    fn on_presence_changed(&self, server: &TcpServer, _client_id: &str) {
        if let Some(voice) = self.voice.as_ref()
            && let Ok(eval) = server.role_evaluator()
        {
            refresh_role_publishers(
                server,
                voice.as_ref(),
                &self.voice_state.publisher_guard_mu,
                &eval,
            );
        }
    }

    fn on_channel_joined(&self, server: &Arc<TcpServer>, client_id: &str) {
        if !self.voice_state.connecting.is_connected(client_id) {
            self.voice_state.connecting.mark(server, client_id, true);
        }
    }

    async fn on_policy_reconcile(&self, server: &TcpServer, evaluator: &RoleEvaluator) {
        if let Some(voice) = self.voice.as_ref() {
            refresh_role_publishers(
                server,
                voice.as_ref(),
                &self.voice_state.publisher_guard_mu,
                evaluator,
            );
        }
        self.recordings
            .reconcile_revoked_owners(server, self.recorder.as_ref(), evaluator)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use noxa_authorization::{Capability, ChannelPolicy, Role, RoleMember, RolePolicy};
    use noxa_broadcast::{Broadcaster, Observers};
    use noxa_config::Config;
    use noxa_netproto::{
        Error as WireError, MSG_ERROR, MSG_RELAY_REQUEST, MSG_RELAY_RESPONSE, RelayRequest,
        RelayResponse, VideoOperatorDiagnostics, VideoOperatorPublication, VideoOperatorViewer,
        VoiceIngressDiagnostics, VoiceMediaPath, VoiceSenderDiagnostics, VoiceTelemetry,
        VoiceTransportDiagnostics, decode, encode,
    };
    use noxa_state::{Channel as StateChannel, Client as StateClient, Manager as StateManager};
    use noxa_turn::Manager as TurnManager;
    use noxa_webrtc::{
        LocalCandidateCallback, PublisherAccess, PublisherGuardFn, SLOT_SCREEN,
        StreamRouteDiagnostics, StreamRouteRequest, StreamTimingDiagnostics, StreamTimingRequest,
        VideoPublication,
    };
    use tokio::io::duplex;

    use super::*;
    use crate::deps::{Deps, StaticRoleAuthority};
    use crate::hub::{ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED};
    use crate::stream_diagnostics::{
        handle_stream_operator_diagnostics_http, handle_stream_route_diagnostics_http,
        handle_stream_timing_diagnostics_http,
    };
    use crate::transport::read_frame_limit_async;
    use crate::voice_handlers::{
        VoiceBackendError, handle_voice_diagnostics_http, refresh_role_publishers,
    };

    struct DiagVoice {
        guard: Mutex<Option<PublisherGuardFn>>,
        op_diag: Option<VideoOperatorDiagnostics>,
        route_diag: Option<StreamRouteDiagnostics>,
        timing_diag: Option<StreamTimingDiagnostics>,
        voice_diag: HashMap<String, VoiceTransportDiagnostics>,
    }

    impl MediaVoiceBackend for DiagVoice {
        fn handle_offer(
            &self,
            _: &str,
            _: &str,
            _: Option<LocalCandidateCallback>,
        ) -> Result<String, VoiceBackendError> {
            Ok(String::new())
        }
        fn handle_answer(&self, _: &str, _: &str) -> Result<(), VoiceBackendError> {
            Ok(())
        }
        fn add_ice_candidate(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: u16,
        ) -> Result<(), VoiceBackendError> {
            Ok(())
        }
        fn set_whisper(&self, _: &str, _: &[&str], _: &[i64], _: bool) {}
        fn set_video_quality(&self, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn set_stream_video_quality(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: u64,
            _: u64,
            _: &str,
        ) -> Result<(), String> {
            Ok(())
        }
        fn set_publisher_guard(&self, guard: Option<PublisherGuardFn>) {
            *self.guard.lock().unwrap() = guard;
        }
        fn close_peer(&self, _: &str) {}
        fn video_publications(&self, _: &str) -> Vec<VideoPublication> {
            Vec::new()
        }
        fn video_watch_session(&self, _: &str) -> u64 {
            1
        }
        fn publish_video(&self, _: &str, _: &str, _: u64, _: bool) -> Result<u64, String> {
            Ok(1)
        }
        fn watch_video(
            &self,
            _: &str,
            _: &str,
            _: &str,
            _: u64,
            _: u64,
            _: u64,
            _: bool,
        ) -> Result<bool, String> {
            Ok(true)
        }
        fn video_operator_diagnostics(&self) -> Option<VideoOperatorDiagnostics> {
            self.op_diag.clone()
        }
        fn voice_diagnostics(&self, cid: &str) -> Option<VoiceTransportDiagnostics> {
            self.voice_diag.get(cid).cloned()
        }
        fn stream_route_diagnostics(
            &self,
            _: &StreamRouteRequest,
        ) -> Result<StreamRouteDiagnostics, String> {
            self.route_diag.clone().ok_or_else(|| "none".to_string())
        }
        fn stream_timing_diagnostics(
            &self,
            _: &StreamTimingRequest,
            _: &str,
        ) -> Result<StreamTimingDiagnostics, String> {
            self.timing_diag.clone().ok_or_else(|| "none".to_string())
        }
    }

    #[tokio::test]
    async fn registered_sessions_relay_revoke_publishers_and_operator_endpoints() {
        let state = Arc::new(StateManager::new());
        state.add_channel(StateChannel {
            channel_id: 1,
            name: "Main".to_string(),
            ..Default::default()
        });
        state.add_channel(StateChannel {
            channel_id: 2,
            name: "Side".to_string(),
            ..Default::default()
        });
        let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
        let turn = TurnManager::new("noxa.test", 32, 1_000_000);
        turn.register("c-pub", "u-pub");
        turn.register("c-admin", "u-admin");

        let policy = RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 1,
            roles: vec![
                Role {
                    id: 1,
                    name: "@everyone".to_string(),
                    permissions: vec![
                        Capability::VIEW_CHANNEL,
                        Capability::CONNECT,
                        Capability::SPEAK,
                        Capability::SHARE_SCREEN,
                    ],
                    ..Default::default()
                },
                Role {
                    id: 2,
                    name: "Admin".to_string(),
                    position: 10,
                    permissions: vec![Capability::KICK_MEMBERS, Capability::VIEW_CONNECTION_INFO],
                    ..Default::default()
                },
            ],
            members: vec![RoleMember {
                user_id: 2,
                role_ids: vec![2],
            }],
            channels: vec![
                ChannelPolicy {
                    channel_id: 1,
                    ..Default::default()
                },
                ChannelPolicy {
                    channel_id: 2,
                    ..Default::default()
                },
            ],
            ..Default::default()
        };

        let mut voice_diag = HashMap::new();
        voice_diag.insert(
            "c-pub".to_string(),
            VoiceTransportDiagnostics {
                connection_state: "connected".to_string(),
                receiver_reports: Vec::new(),
                paths: vec![VoiceMediaPath {
                    publisher_id: "c-pub".to_string(),
                    slot: "mic".to_string(),
                    output_ssrc: 55,
                    ingress: Some(VoiceIngressDiagnostics {
                        ssrc: 44,
                        started_at: 10,
                        stale: false,
                        ..Default::default()
                    }),
                }],
            },
        );
        let token_hex = "b".repeat(64);
        let diag_voice = Arc::new(DiagVoice {
            guard: Mutex::new(None),
            op_diag: Some(VideoOperatorDiagnostics {
                sampled_at: 500,
                publications: vec![VideoOperatorPublication {
                    publisher_id: "c-pub".to_string(),
                    slot: SLOT_SCREEN.to_string(),
                    generation: 1,
                    channel_id: 1,
                    viewers: vec![VideoOperatorViewer {
                        client_id: "c-admin".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                }],
                truncated: false,
            }),
            route_diag: Some(StreamRouteDiagnostics {
                channel_id: 1,
                publisher_id: "c-pub".to_string(),
                slot: SLOT_SCREEN.to_string(),
                generation: 1,
                ssrc: 3003,
                route_token: token_hex.clone(),
                ..Default::default()
            }),
            timing_diag: Some(StreamTimingDiagnostics {
                generation: 1,
                ssrc: 3003,
                peer_id: "peer-1".to_string(),
                ..Default::default()
            }),
            voice_diag,
        });

        let mut builder = MediaExtension::builder();
        builder.voice = Some(diag_voice.clone());
        let ext = builder.build();

        let server = TcpServer::new(
            Config::default(),
            Deps {
                state: Some(Arc::clone(&state)),
                broadcast: Some(bc.clone()),
                authority: Some(Arc::new(StaticRoleAuthority::new(policy))),
                relay: Some(turn.clone()),
                extension_dispatcher: Some(ext.clone()),
                ..Default::default()
            },
        );

        let (pub_srv, mut pub_cli) = duplex(16384);
        let pub_client = Client::new(
            "c-pub".to_string(),
            "127.0.0.1:40001".to_string(),
            false,
            String::new(),
            "tcp",
            Some(Box::new(pub_srv)),
        );
        pub_client.set_identity("u-pub", "Publisher", 3, false);
        pub_client.set_auth_metadata("0.7.1", false, false, false);
        server.register_client(&pub_client);
        state.add_client(StateClient {
            client_id: "c-pub".to_string(),
            user_id: 3,
            unique_id: "u-pub".to_string(),
            nickname: "Publisher".to_string(),
            e2e_public_key: STANDARD.encode([9u8; 32]),
            ..Default::default()
        });
        state.move_client("c-pub", 1).unwrap();

        let (adm_srv, mut adm_cli) = duplex(16384);
        let adm_client = Client::new(
            "c-admin".to_string(),
            "127.0.0.1:40002".to_string(),
            false,
            String::new(),
            "tcp",
            Some(Box::new(adm_srv)),
        );
        adm_client.set_identity("u-admin", "Admin", 2, false);
        adm_client.set_auth_metadata("0.7.1", false, false, false);
        server.register_client(&adm_client);
        state.add_client(StateClient {
            client_id: "c-admin".to_string(),
            user_id: 2,
            unique_id: "u-admin".to_string(),
            nickname: "Admin".to_string(),
            e2e_public_key: STANDARD.encode([8u8; 32]),
            ..Default::default()
        });
        state.move_client("c-admin", 1).unwrap();

        // can_talk & can_publish_video & refresh_role_publishers.
        assert!(ext.voice_state().can_talk(&server, "c-pub"));
        assert!(ext.voice_state().can_publish_video(&server, "c-pub"));
        let eval = server.role_evaluator().unwrap();
        refresh_role_publishers(
            &server,
            diag_voice.as_ref(),
            &ext.voice_state().publisher_guard_mu,
            &eval,
        );
        let guard_fn = diag_voice.guard.lock().unwrap().clone().unwrap();
        assert!(guard_fn(PublisherAccess {
            subscriber_id: "c-admin".to_string(),
            publisher_id: "c-pub".to_string(),
            channel_id: 1,
            subscriber_channel_id: 1,
        }));
        // Invisible publisher hidden from non-admin member, visible to admin.
        state.set_status("c-pub", "invisible", "");
        refresh_role_publishers(
            &server,
            diag_voice.as_ref(),
            &ext.voice_state().publisher_guard_mu,
            &eval,
        );
        let guard_fn = diag_voice.guard.lock().unwrap().clone().unwrap();
        assert!(guard_fn(PublisherAccess {
            subscriber_id: "c-admin".to_string(),
            publisher_id: "c-pub".to_string(),
            channel_id: 1,
            subscriber_channel_id: 1,
        }));
        state.set_status("c-pub", "online", "");

        // Operator streams endpoint returns enriched publisher & viewer metadata.
        let empty_hdrs = HashMap::new();
        let op = handle_stream_operator_diagnostics_http(
            &server,
            Some(diag_voice.as_ref()),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "GET",
            "publisher_id=c-pub",
            &empty_hdrs,
        );
        assert_eq!(op.status, 200);
        assert_eq!(op.cache_control, "no-store");
        let op_text = String::from_utf8(op.body).unwrap();
        assert!(op_text.contains("Publisher"));
        assert!(op_text.contains("Admin"));

        // Route diagnostics returns 200 for live publisher.
        let rq = format!(
            "publisher_id=c-pub&slot=screen&generation=1&ssrc=3003&route_token={token_hex}"
        );
        let r_ok = handle_stream_route_diagnostics_http(
            &server,
            Some(diag_voice.as_ref()),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "GET",
            &rq,
            &empty_hdrs,
        );
        assert_eq!(r_ok.status, 200);
        assert_eq!(r_ok.cache_control, "no-store");

        // Timing diagnostics POST with explicit diagnostic header returns 200 on loopback.
        let tq = format!("{rq}&peer_id=peer-1&ingress_started_at=100");
        let mut hdrs = HashMap::new();
        hdrs.insert(
            "X-NoXa-Diagnostic".to_string(),
            "upstream-timing".to_string(),
        );
        let t_ok = handle_stream_timing_diagnostics_http(
            &server,
            Some(diag_voice.as_ref()),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "POST",
            &tq,
            &hdrs,
            0,
        );
        assert_eq!(t_ok.status, 200);

        // Voice diagnostics HTTP returns correlated telemetry for registered client.
        let epoch = state.get_client("c-pub").unwrap().channel_epoch;
        pub_client.set_voice_telemetry(
            VoiceTelemetry {
                channel_id: 1,
                connection_state: "connected".to_string(),
                output_state: "running".to_string(),
                senders: vec![VoiceSenderDiagnostics {
                    ssrc: 44,
                    ..Default::default()
                }],
                ..Default::default()
            },
            epoch,
            std::time::SystemTime::now(),
        );
        let v_ok = handle_voice_diagnostics_http(
            &server,
            ext.voice_state(),
            Some(diag_voice.as_ref()),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
            "GET",
            "c-pub",
            "",
            &empty_hdrs,
        );
        assert_eq!(v_ok.status, 200);
        assert_eq!(v_ok.cache_control, "no-store");
        assert!(String::from_utf8(v_ok.body).unwrap().contains("Publisher"));

        // Relay revoke: member cannot revoke admin, admin can revoke member, rate limit applies.
        let bad_rev = encode(
            MSG_RELAY_REQUEST,
            &RelayRequest {
                action: "revoke".to_string(),
                session_id: "c-admin".to_string(),
                all_sessions: false,
            },
        )
        .unwrap();
        server.dispatch(&pub_client, &bad_rev).await.unwrap();
        let f = tokio::time::timeout(
            Duration::from_secs(1),
            read_frame_limit_async(&mut pub_cli, 65536),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(f.msg_type, MSG_ERROR.raw());
        let err: WireError = decode(Some(&f)).unwrap();
        assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

        // Immediate second revoke by same actor hits 1s cooldown.
        server.dispatch(&pub_client, &bad_rev).await.unwrap();
        let f2 = tokio::time::timeout(
            Duration::from_secs(1),
            read_frame_limit_async(&mut pub_cli, 65536),
        )
        .await
        .unwrap()
        .unwrap();
        let err2: WireError = decode(Some(&f2)).unwrap();
        assert_eq!(err2.code, ERR_CODE_MALFORMED);

        // Admin revokes c-pub's relay sessions cleanly.
        let adm_rev = encode(
            MSG_RELAY_REQUEST,
            &RelayRequest {
                action: "revoke".to_string(),
                session_id: "c-pub".to_string(),
                all_sessions: true,
            },
        )
        .unwrap();
        server.dispatch(&adm_client, &adm_rev).await.unwrap();
        let f3 = tokio::time::timeout(
            Duration::from_secs(1),
            read_frame_limit_async(&mut adm_cli, 65536),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(f3.msg_type, MSG_RELAY_RESPONSE.raw());
        let rev_res: RelayResponse = decode(Some(&f3)).unwrap();
        assert_eq!(rev_res.action, "revoke");
        assert_eq!(rev_res.session_id, "c-pub");
    }
}
