//! Comprehensive integration & unit tests for Phase 6 Wave 6D
//! (Voice, Video, Media E2EE, Limits, Seats, Recording Notice, Streams,
//! Diagnostics, Managed Relay, Private Calls, and `MediaExtension`).

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_authorization::{
    Capability, ChannelPolicy, OverrideEffect, Role, RoleChange, RoleChangeKind, RoleEvaluator,
    RoleMember, RoleOverride, RolePolicy,
};
use noxa_broadcast::{Broadcaster, ChannelNode, ClientInfo, Observers, TreeSnapshot};
use noxa_config::Config;
use noxa_netproto::{
    AudioStateSaved, AudioStateSet, AuthResponse, CALL_STATE_ELSEWHERE, CAPABILITY_AUDIO_STATE,
    CAPABILITY_MANAGED_RELAY, CAPABILITY_MEDIA_E2EE, CAPABILITY_NATIVE_MEDIA_PEER,
    CAPABILITY_STREAM_CODEC, CAPABILITY_STREAM_CODEC_REFRESH, CAPABILITY_STREAM_DIAGNOSTICS,
    CAPABILITY_STREAM_HEVC, CAPABILITY_STREAM_RECEIVER_RECOVERY, CAPABILITY_STREAM_SOURCE_QUALITY,
    CAPABILITY_STREAM_VIDEO_QUALITY, CAPABILITY_VOICE_TELEMETRY, CallRequest, CallResult,
    CallSession, Conversation, ConversationMember, Error as WireError, Frame, IceCandidate,
    MEDIA_E2EE_CODEC_VERSION, MEDIA_E2EE_REASON_CHANNEL_FULL, MEDIA_E2EE_REASON_CLIENT_OUTDATED,
    MEDIA_E2EE_REASON_INVISIBLE, MEDIA_E2EE_REASON_KEYLESS_GUEST, MEDIA_E2EE_REASON_PREVIEW,
    MEDIA_E2EE_REASON_RECORDING, MEDIA_E2EE_REASON_UNAVAILABLE, MEDIA_E2EE_REASON_WHISPER,
    MEDIA_E2EE_VERSION, MSG_AUDIO_STATE_SET, MSG_AUTH_RESPONSE, MSG_CALL_REQUEST, MSG_ERROR,
    MSG_EVENT, MSG_ICE_CANDIDATE, MSG_MEDIA_LIMITS_CHANGED, MSG_MEDIA_LIMITS_SAVED,
    MSG_MEDIA_LIMITS_SET, MSG_POSITION_UPDATE, MSG_PRIORITY_SPEAKER, MSG_RECORDING_CONTROL,
    MSG_RELAY_REQUEST, MSG_RELAY_RESPONSE, MSG_SCREEN_SHARE, MSG_VIDEO_QUALITY,
    MSG_VIDEO_STREAM_CONTROL, MSG_VOICE_QUEUE_REQUEST, MSG_VOICE_TELEMETRY, MSG_WEBRTC_ANSWER,
    MSG_WEBRTC_OFFER, MSG_WHISPER_SET, MediaControlSaved, MediaLimits, MediaLimitsChanged,
    MediaLimitsSaved, MediaLimitsSet, PEER_NATIVE, PositionUpdate, PrioritySpeaker,
    RecordingControl, RelayRequest, RelayResponse, ScreenShare, TrackSlot,
    VideoOperatorDiagnostics, VideoOperatorPublication, VideoOperatorViewer, VideoQuality,
    VideoSenderDiagnostics, VideoStreamControl, VideoStreamDiagnostics,
    VideoStreamLayerDiagnostics, VideoStreamResult, VoiceIngressDiagnostics, VoiceMediaPath,
    VoiceQueueRequest, VoiceQueueResult, VoiceReceiverDiagnostics, VoiceSenderDiagnostics,
    VoiceServerTrack, VoiceTelemetry, VoiceTransportDiagnostics, WebRTCAnswer, WebRTCOffer,
    WhisperSet, decode, encode,
};
use noxa_server::{
    AuditStore, BackendError, CallPushNotice, ChannelLifecycleBackend, Client, Deps, DispatchError,
    ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE,
    EVENT_AUDIO_STATE_CHANGED, EVENT_MEDIA_DEVICE_CHANGED, EVENT_PRIVATE_CALL,
    EVENT_PRIVATE_CALL_SIGNAL, EVENT_SPEAKING_CHANGED, EVENT_STREAM_UPLOAD_CHANGED,
    EVENT_STREAM_WATCH_STARTED, EVENT_VOICE_QUEUE_CHANGED, EVENT_WHISPER, ExtensionDispatcher,
    GroupCallBuilderFn, MEDIA_E2EE_MAX_VOICE, MEDIA_LIMITS_NOTIFICATION, MediaE2eeConfig,
    MediaExtension, MediaLimitsCommitter, MediaRecorderBackend, MediaSeatId, MediaSeats,
    MediaVoiceBackend, PersistMediaLimitsFn, PrivateCallStore, PrivateCallsManager, PushNotifyHook,
    RecordingNoticeManager, RoleAuthorityBackend, ServerSettingsStore, StartedRecording,
    StaticRoleAuthority, TalkDecision, TcpServer, VoiceBackendError, VoiceConnecting,
    attach_video_sender_report, canonical_dm_key, correlate_voice_path,
    handle_stream_operator_diagnostics_http, handle_stream_route_diagnostics_http,
    handle_stream_timing_diagnostics_http, handle_voice_diagnostics_http, is_direct_loopback,
    is_valid_uuid, new_uuid_v4, project_call, read_frame_limit_async, reconcile_relay,
    relay_allowed, resolve_talk, same_voice_queue, stream_operator_filter, stream_route_query,
    stream_timing_query,
};
use noxa_state::{Channel as StateChannel, Client as StateClient, Manager as StateManager};
use noxa_store::AuditEntry;
use noxa_turn::Manager as TurnManager;
use noxa_webrtc::{
    LocalCandidateCallback, PublisherGuardFn, SLOT_CAM, SLOT_SCREEN, StreamRouteDiagnostics,
    StreamRouteRequest, StreamTimingDiagnostics, StreamTimingRequest, VideoBounds,
    VideoPublication, native_peer_id,
};
use tokio::io::{DuplexStream, duplex};

// --- Test Harness & Mock Backends ---

type AuditRow = (String, String, String, String, Vec<i64>);

struct MemAudit {
    entries: Mutex<Vec<AuditRow>>,
}

impl MemAudit {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            entries: Mutex::new(Vec::new()),
        })
    }

    fn list(&self) -> Vec<AuditRow> {
        self.entries.lock().unwrap().clone()
    }
}

#[async_trait]
impl AuditStore for MemAudit {
    async fn audit_scoped(
        &self,
        actor: &str,
        action: &str,
        target: &str,
        detail: &str,
        channel_ids: &[i64],
    ) {
        self.entries.lock().unwrap().push((
            actor.to_string(),
            action.to_string(),
            target.to_string(),
            detail.to_string(),
            channel_ids.to_vec(),
        ));
    }

    async fn audit_list(&self, _before: i64, _limit: i64) -> Result<Vec<AuditEntry>, BackendError> {
        Ok(Vec::new())
    }
}

struct MemSettings {
    values: Mutex<HashMap<String, String>>,
    fail_save: Mutex<bool>,
}

impl MemSettings {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            values: Mutex::new(HashMap::new()),
            fail_save: Mutex::new(false),
        })
    }
}

#[async_trait]
impl ServerSettingsStore for MemSettings {
    async fn get_plain_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, BackendError> {
        let map = self.values.lock().unwrap();
        Ok(keys
            .iter()
            .filter_map(|k| map.get(*k).map(|v| ((*k).to_string(), v.clone())))
            .collect())
    }

    async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        _key_id: u32,
    ) -> Result<(), BackendError> {
        if *self.fail_save.lock().unwrap() {
            return Err(BackendError::Unavailable("db down".to_string()));
        }
        let mut map = self.values.lock().unwrap();
        for (k, v) in values {
            map.insert(k.clone(), v.clone());
        }
        Ok(())
    }

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), BackendError> {
        let map = self.values.lock().unwrap();
        Ok((map.get(key).cloned().unwrap_or_default(), 0))
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        _key_id: u32,
    ) -> Result<(), BackendError> {
        self.values
            .lock()
            .unwrap()
            .insert(key.to_string(), value.to_string());
        Ok(())
    }
}

struct MockLimitsCommitter {
    committed: Mutex<Vec<(i64, VideoBounds)>>,
}

impl MockLimitsCommitter {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            committed: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl MediaLimitsCommitter for MockLimitsCommitter {
    async fn commit_video_limits(
        &self,
        bitrate: i64,
        bounds: VideoBounds,
        persist: PersistMediaLimitsFn,
    ) -> Result<(), BackendError> {
        persist().await?;
        self.committed.lock().unwrap().push((bitrate, bounds));
        Ok(())
    }
}

#[derive(Default)]
struct MockVoiceState {
    offers: Vec<(String, String)>,
    answers: Vec<(String, String)>,
    ice: Vec<(String, String, String, u16)>,
    slots: HashMap<String, HashMap<String, String>>,
    native_offers: Vec<(String, String)>,
    native_closed: Vec<String>,
    closed_peers: Vec<String>,
    whisper_calls: Vec<(String, Vec<String>, Vec<i64>, bool)>,
    whisper_targets: HashMap<String, Vec<String>>,
    global_quality: Vec<(String, String)>,
    stream_quality: Vec<(String, String, String, u64, u64, String)>,
    offer_err: Option<VoiceBackendError>,
    native_offer_err: Option<VoiceBackendError>,
    answer_err: Option<VoiceBackendError>,
    emit_candidate: Option<(String, String, u16)>,
    publications: Vec<VideoPublication>,
    watch_session: u64,
    previews: HashMap<(String, String, u64), (Vec<u8>, i64)>,
    keyframes: Vec<(String, String, String)>,
    resets: Vec<(String, String, String, u64, u64, u64)>,
    stream_diag: Option<VideoStreamDiagnostics>,
    operator_diag: Option<VideoOperatorDiagnostics>,
    voice_diag: HashMap<String, VoiceTransportDiagnostics>,
    route_diag: Option<StreamRouteDiagnostics>,
    timing_diag: Option<StreamTimingDiagnostics>,
    timing_actions: Vec<String>,
    publisher_guard: Option<PublisherGuardFn>,
    offer_sender: Option<noxa_webrtc::OfferSenderFn>,
    supports_native: bool,
    supports_source: bool,
    supports_codec: bool,
    supports_hevc: bool,
    supports_recovery: bool,
    supports_diag: bool,
}

struct MockVoice {
    st: Mutex<MockVoiceState>,
    /// The next offer is worked on until this sends (or is dropped).
    offer_gate: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl MockVoice {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            st: Mutex::new(MockVoiceState {
                watch_session: 7,
                supports_native: true,
                supports_source: true,
                supports_codec: true,
                supports_hevc: true,
                supports_recovery: true,
                supports_diag: true,
                ..Default::default()
            }),
            offer_gate: Mutex::new(None),
        })
    }
}

impl MediaVoiceBackend for MockVoice {
    fn handle_offer(
        &self,
        client_id: &str,
        offer_sdp: &str,
        on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, VoiceBackendError> {
        let mut st = self.st.lock().unwrap();
        st.offers
            .push((client_id.to_string(), offer_sdp.to_string()));
        let gate = self.offer_gate.lock().unwrap().take();
        if let Some(gate) = gate {
            drop(st);
            let _ = gate.recv();
            st = self.st.lock().unwrap();
        }
        if let Some(err) = st.offer_err.clone() {
            return Err(err);
        }
        if let Some((cand, mid, idx)) = st.emit_candidate.clone()
            && let Some(cb) = on_local_candidate
        {
            cb(&cand, &mid, idx);
        }
        Ok(format!("v=0-answer-{client_id}"))
    }

    fn handle_answer(&self, client_id: &str, answer_sdp: &str) -> Result<(), VoiceBackendError> {
        let mut st = self.st.lock().unwrap();
        st.answers
            .push((client_id.to_string(), answer_sdp.to_string()));
        if let Some(err) = st.answer_err.clone() {
            return Err(err);
        }
        Ok(())
    }

    fn add_ice_candidate(
        &self,
        peer_id: &str,
        candidate: &str,
        sdp_mid: &str,
        mline_index: u16,
    ) -> Result<(), VoiceBackendError> {
        self.st.lock().unwrap().ice.push((
            peer_id.to_string(),
            candidate.to_string(),
            sdp_mid.to_string(),
            mline_index,
        ));
        Ok(())
    }

    fn declare_track_slots(&self, client_id: &str, slots: &HashMap<String, String>) {
        self.st
            .lock()
            .unwrap()
            .slots
            .insert(client_id.to_string(), slots.clone());
    }

    fn set_whisper(&self, client_id: &str, client_ids: &[&str], channel_ids: &[i64], active: bool) {
        self.st.lock().unwrap().whisper_calls.push((
            client_id.to_string(),
            client_ids.iter().map(|s| (*s).to_string()).collect(),
            channel_ids.to_vec(),
            active,
        ));
    }

    fn whisper_targets(&self, client_id: &str) -> Vec<String> {
        self.st
            .lock()
            .unwrap()
            .whisper_targets
            .get(client_id)
            .cloned()
            .unwrap_or_default()
    }

    fn set_video_quality(&self, client_id: &str, quality: &str) -> Result<(), String> {
        self.st
            .lock()
            .unwrap()
            .global_quality
            .push((client_id.to_string(), quality.to_string()));
        Ok(())
    }

    fn set_stream_video_quality(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        quality: &str,
    ) -> Result<(), String> {
        self.st.lock().unwrap().stream_quality.push((
            subscriber.to_string(),
            publisher.to_string(),
            slot.to_string(),
            generation,
            session,
            quality.to_string(),
        ));
        Ok(())
    }

    fn set_publisher_guard(&self, guard: Option<PublisherGuardFn>) {
        self.st.lock().unwrap().publisher_guard = guard;
    }

    fn close_peer(&self, client_id: &str) {
        self.st
            .lock()
            .unwrap()
            .closed_peers
            .push(client_id.to_string());
    }

    fn supports_native_peer(&self) -> bool {
        self.st.lock().unwrap().supports_native
    }

    fn handle_native_offer(
        &self,
        client_id: &str,
        offer_sdp: &str,
        _slots: &HashMap<String, String>,
        _on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, VoiceBackendError> {
        let mut st = self.st.lock().unwrap();
        st.native_offers
            .push((client_id.to_string(), offer_sdp.to_string()));
        if let Some(err) = st.native_offer_err.clone() {
            return Err(err);
        }
        Ok(format!("v=0-native-answer-{client_id}"))
    }

    fn close_native_peer(&self, client_id: &str) -> Result<(), VoiceBackendError> {
        self.st
            .lock()
            .unwrap()
            .native_closed
            .push(client_id.to_string());
        Ok(())
    }

    fn video_publications(&self, _subscriber: &str) -> Vec<VideoPublication> {
        self.st.lock().unwrap().publications.clone()
    }

    fn video_watch_session(&self, _subscriber: &str) -> u64 {
        self.st.lock().unwrap().watch_session
    }

    fn publish_video(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
    ) -> Result<u64, String> {
        self.publish_video_with_formats(publisher, slot, generation, active, "", &[], 0, 0)
    }

    fn supports_source_quality(&self) -> bool {
        self.st.lock().unwrap().supports_source
    }

    fn supports_single_codec(&self) -> bool {
        self.st.lock().unwrap().supports_codec
    }

    fn supports_hevc(&self) -> bool {
        self.st.lock().unwrap().supports_hevc
    }

    fn set_offer_sender(&self, sender: Option<noxa_webrtc::OfferSenderFn>) {
        self.st.lock().unwrap().offer_sender = sender;
    }

    fn publish_video_with_formats(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
        hevc_level: u8,
        codec_revision: u64,
    ) -> Result<u64, String> {
        let mut st = self.st.lock().unwrap();
        if !active {
            st.publications
                .retain(|p| !(p.publisher_id == publisher && p.slot == slot));
            return Ok(generation);
        }
        let next_gen = generation.max(1);
        st.publications
            .retain(|p| !(p.publisher_id == publisher && p.slot == slot));
        st.publications.push(VideoPublication {
            publisher_id: publisher.to_string(),
            slot: slot.to_string(),
            generation: next_gen,
            quality_mode: mode.to_string(),
            upload_active: Some(true),
            codec: codecs.first().copied().unwrap_or("vp8").to_string(),
            hevc_level_id: hevc_level,
            codec_revision,
            ..Default::default()
        });
        Ok(next_gen)
    }

    fn watch_video(
        &self,
        _subscriber: &str,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
        _revision: u64,
        _session: u64,
        active: bool,
    ) -> Result<bool, String> {
        Ok(active)
    }

    fn watch_video_with_formats(
        &self,
        _subscriber: &str,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
        _revision: u64,
        _session: u64,
        active: bool,
        _codecs: &[&str],
        _hevc_level: u8,
    ) -> Result<bool, String> {
        Ok(active)
    }

    fn supports_receiver_recovery(&self) -> bool {
        self.st.lock().unwrap().supports_recovery
    }

    fn reset_stream_receiver(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        revision: u64,
    ) -> Result<(), String> {
        self.st.lock().unwrap().resets.push((
            subscriber.to_string(),
            publisher.to_string(),
            slot.to_string(),
            generation,
            session,
            revision,
        ));
        Ok(())
    }

    fn request_viewer_keyframe(&self, subscriber: &str, publisher: &str, slot: &str) -> bool {
        let mut st = self.st.lock().unwrap();
        st.keyframes.push((
            subscriber.to_string(),
            publisher.to_string(),
            slot.to_string(),
        ));
        st.publications
            .iter()
            .any(|p| p.publisher_id == publisher && p.slot == slot)
    }

    fn set_video_preview(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        jpeg: &[u8],
    ) -> Result<(), String> {
        self.st.lock().unwrap().previews.insert(
            (publisher.to_string(), slot.to_string(), generation),
            (jpeg.to_vec(), 123456),
        );
        Ok(())
    }

    fn video_preview(
        &self,
        _subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
    ) -> Result<(Vec<u8>, i64), String> {
        self.st
            .lock()
            .unwrap()
            .previews
            .get(&(publisher.to_string(), slot.to_string(), generation))
            .cloned()
            .ok_or_else(|| "preview not found".to_string())
    }

    fn supports_stream_diagnostics(&self) -> bool {
        self.st.lock().unwrap().supports_diag
    }

    fn stream_diagnostics(
        &self,
        _subscriber: &str,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
        _session: u64,
    ) -> Result<VideoStreamDiagnostics, String> {
        self.st
            .lock()
            .unwrap()
            .stream_diag
            .clone()
            .ok_or_else(|| "not found".to_string())
    }

    fn video_operator_diagnostics(&self) -> Option<VideoOperatorDiagnostics> {
        self.st.lock().unwrap().operator_diag.clone()
    }

    fn voice_diagnostics(&self, client_id: &str) -> Option<VoiceTransportDiagnostics> {
        self.st.lock().unwrap().voice_diag.get(client_id).cloned()
    }

    fn stream_route_diagnostics(
        &self,
        _req: &StreamRouteRequest,
    ) -> Result<StreamRouteDiagnostics, String> {
        self.st
            .lock()
            .unwrap()
            .route_diag
            .clone()
            .ok_or_else(|| "unavailable".to_string())
    }

    fn stream_timing_diagnostics(
        &self,
        _req: &StreamTimingRequest,
        action: &str,
    ) -> Result<StreamTimingDiagnostics, String> {
        let mut st = self.st.lock().unwrap();
        st.timing_actions.push(action.to_string());
        st.timing_diag
            .clone()
            .ok_or_else(|| "unavailable".to_string())
    }
}

struct MockRecorder {
    active: Mutex<HashMap<i64, tokio::sync::oneshot::Sender<()>>>,
    stopped: Mutex<Vec<i64>>,
}

impl MockRecorder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(HashMap::new()),
            stopped: Mutex::new(Vec::new()),
        })
    }

    fn finish_capture(&self, channel_id: i64) {
        if let Some(tx) = self.active.lock().unwrap().remove(&channel_id) {
            let _ = tx.send(());
        }
    }
}

#[async_trait]
impl MediaRecorderBackend for MockRecorder {
    async fn start(&self, channel_id: i64) -> Result<StartedRecording, BackendError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.active.lock().unwrap().insert(channel_id, tx);
        Ok(StartedRecording {
            file_path: format!("/recordings/ch-{channel_id}.mkv"),
            done: Some(rx),
        })
    }

    async fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
        if self.active.lock().unwrap().remove(&channel_id).is_some() {
            self.stopped.lock().unwrap().push(channel_id);
            Ok(())
        } else {
            Err(BackendError::Unavailable("not recording".to_string()))
        }
    }
}

struct StateChannelLifecycle {
    state: Arc<StateManager>,
}

#[async_trait]
impl ChannelLifecycleBackend for StateChannelLifecycle {
    async fn channel_exists(&self, channel_id: i64) -> bool {
        self.state.get_channel(channel_id).is_some()
    }
}

struct MemCallStore {
    saved: Mutex<HashMap<String, CallSession>>,
    groups: Mutex<HashMap<String, Conversation>>,
    fail_after_commit: Mutex<bool>,
    save_delay: Mutex<Option<Duration>>,
}

impl MemCallStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            saved: Mutex::new(HashMap::new()),
            groups: Mutex::new(HashMap::new()),
            fail_after_commit: Mutex::new(false),
            save_delay: Mutex::new(None),
        })
    }
}

#[async_trait]
impl PrivateCallStore for MemCallStore {
    async fn save_private_call(&self, call: &CallSession) -> Result<(), BackendError> {
        let delay = *self.save_delay.lock().unwrap();
        if let Some(d) = delay {
            tokio::time::sleep(d).await;
        }
        let mut map = self.saved.lock().unwrap();
        if let Some(existing) = map.get(&call.id) {
            if call.revision == existing.revision && existing != call {
                return Err(BackendError::Internal(
                    "private call revision conflict".to_string(),
                ));
            }
            if call.revision <= existing.revision {
                return Ok(());
            }
        }
        map.insert(call.id.clone(), call.clone());
        let mut fail_once = self.fail_after_commit.lock().unwrap();
        if *fail_once {
            *fail_once = false;
            return Err(BackendError::Unavailable(
                "simulated ack failure after commit".to_string(),
            ));
        }
        Ok(())
    }

    async fn private_call_history(&self, uid: &str) -> Result<Vec<CallSession>, BackendError> {
        let map = self.saved.lock().unwrap();
        let mut list: Vec<CallSession> = map
            .values()
            .filter(|c| c.participants.iter().any(|p| p.unique_id == uid))
            .cloned()
            .collect();
        list.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(b.id.cmp(&a.id)));
        Ok(list)
    }

    async fn private_call_history_before(
        &self,
        uid: &str,
        _before_id: &str,
    ) -> Result<Option<Vec<CallSession>>, BackendError> {
        self.private_call_history(uid).await.map(Some)
    }

    async fn start_private_group_call(
        &self,
        uid: &str,
        group_id: &str,
        build: GroupCallBuilderFn,
    ) -> Result<CallSession, BackendError> {
        let group = self
            .groups
            .lock()
            .unwrap()
            .get(group_id)
            .cloned()
            .ok_or_else(|| BackendError::Unavailable("group not found".to_string()))?;
        if !group
            .members
            .iter()
            .any(|m| m.unique_id == uid && !m.pending)
        {
            return Err(BackendError::Unavailable("denied".to_string()));
        }
        let call = build(group).await?;
        self.save_private_call(&call).await?;
        Ok(call)
    }
}

struct MockPushHook {
    reachable: Mutex<HashMap<String, bool>>,
    notified: Mutex<Vec<(String, CallPushNotice)>>,
    cleared: Mutex<Vec<(String, String)>>,
}

impl MockPushHook {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reachable: Mutex::new(HashMap::new()),
            notified: Mutex::new(Vec::new()),
            cleared: Mutex::new(Vec::new()),
        })
    }
}

#[async_trait]
impl PushNotifyHook for MockPushHook {
    async fn push_reachable(&self, uid: &str) -> bool {
        self.reachable
            .lock()
            .unwrap()
            .get(uid)
            .copied()
            .unwrap_or(false)
    }

    fn push_notify(&self, uid: &str, notice: CallPushNotice) {
        self.notified
            .lock()
            .unwrap()
            .push((uid.to_string(), notice));
    }

    fn push_clear(&self, uid: &str, tag: &str) {
        self.cleared
            .lock()
            .unwrap()
            .push((uid.to_string(), tag.to_string()));
    }
}

fn full_role_policy(owner_id: i64, mod_id: i64, member_id: i64) -> RolePolicy {
    let everyone = Role {
        id: 1,
        name: "@everyone".to_string(),
        position: 0,
        permissions: vec![
            Capability::VIEW_CHANNEL,
            Capability::CONNECT,
            Capability::SPEAK,
            Capability::WHISPER,
            Capability::PRIORITY_SPEAKER,
            Capability::SHARE_CAMERA,
            Capability::SHARE_SCREEN,
        ],
        ..Default::default()
    };
    let moderator = Role {
        id: 2,
        name: "Moderator".to_string(),
        position: 10,
        permissions: vec![
            Capability::MUTE_MEMBERS,
            Capability::KICK_MEMBERS,
            Capability::VIEW_CONNECTION_INFO,
            Capability::RECORD_CHANNEL,
        ],
        ..Default::default()
    };
    RolePolicy {
        revision: 1,
        owner_id,
        everyone_id: 1,
        roles: vec![everyone, moderator],
        members: vec![
            RoleMember {
                user_id: mod_id,
                role_ids: vec![2],
            },
            RoleMember {
                user_id: member_id,
                role_ids: vec![],
            },
        ],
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
    }
}

fn make_client(
    state: &Arc<StateManager>,
    bc: &Broadcaster,
    id: &str,
    uid: &str,
    nick: &str,
    user_id: i64,
    channel_id: i64,
) -> (Arc<Client>, DuplexStream, noxa_broadcast::Receiver) {
    let (server_end, client_end) = duplex(65536);
    let client = Client::new(
        id.to_string(),
        "127.0.0.1:40000".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(server_end)),
    );
    client.set_identity(uid, nick, user_id, false);
    client.set_device_id(&format!("dev-{id}"));
    let key = STANDARD.encode([42u8; 32]);
    state.add_client(StateClient {
        client_id: id.to_string(),
        user_id,
        unique_id: uid.to_string(),
        nickname: nick.to_string(),
        channel_id: 0,
        e2e_public_key: key,
        ..Default::default()
    });
    if channel_id > 0 {
        state.move_client(id, channel_id).unwrap();
    }
    let rx = bc.register(id).expect("register broadcaster client");
    (client, client_end, rx)
}

async fn read_next_frame(stream: &mut DuplexStream) -> Frame {
    tokio::time::timeout(
        Duration::from_secs(2),
        read_frame_limit_async(stream, 1024 * 1024),
    )
    .await
    .expect("timed out reading frame")
    .expect("read frame failed")
}

fn make_channel(id: i64, name: &str) -> StateChannel {
    StateChannel {
        channel_id: id,
        name: name.to_string(),
        ..Default::default()
    }
}

// ===========================================================================
// 1. Voice Signaling, Native Peer, Connecting, Audio State, Voice Queue
// ===========================================================================

#[tokio::test]
async fn voice_signaling_offer_answer_ice_and_native_peer() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    voice.st.lock().unwrap().emit_candidate = Some((
        "candidate:1 1 UDP 2122252543 192.0.2.1 54400 typ host".to_string(),
        "0".to_string(),
        0,
    ));

    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let deps = Deps {
        state: Some(Arc::clone(&state)),
        broadcast: Some(bc.clone()),
        authority: Some(authority),
        extension_dispatcher: Some(ext.clone()),
        ..Default::default()
    };
    let server = TcpServer::new(Config::default(), deps);
    let (client, mut reader, _rx) = make_client(&state, &bc, "c1", "u-alice", "Alice", 3, 1);

    // 1) Browser WebRTC offer with track slot declarations.
    let offer = WebRTCOffer {
        sdp: "v=0-offer".to_string(),
        tracks: vec![TrackSlot {
            track_id: "trk-screen".to_string(),
            slot: SLOT_SCREEN.to_string(),
        }],
        ..Default::default()
    };
    let frame = encode(MSG_WEBRTC_OFFER, &offer).unwrap();
    server.dispatch(&client, &frame).await.unwrap();

    let reply = read_next_frame(&mut reader).await;
    assert_eq!(reply.msg_type, MSG_WEBRTC_ANSWER.raw());
    let ans: WebRTCAnswer = decode(Some(&reply)).unwrap();
    assert_eq!(ans.sdp, "v=0-answer-c1");
    assert!(ans.peer.is_empty());
    assert_eq!(
        voice
            .st
            .lock()
            .unwrap()
            .slots
            .get("c1")
            .unwrap()
            .get("trk-screen")
            .map(String::as_str),
        Some(SLOT_SCREEN)
    );

    // Trickled server ICE candidate arrives asynchronously.
    let ice_frame = read_next_frame(&mut reader).await;
    assert_eq!(ice_frame.msg_type, MSG_ICE_CANDIDATE.raw());
    let ice_msg: IceCandidate = decode(Some(&ice_frame)).unwrap();
    assert!(ice_msg.candidate.contains("192.0.2.1"));
    assert_eq!(ice_msg.sdp_mid, "0");

    // 2) WebRTC answer.
    let ans_frame = encode(
        MSG_WEBRTC_ANSWER,
        &WebRTCAnswer {
            sdp: "v=0-client-ans".to_string(),
            peer: String::new(),
        },
    )
    .unwrap();
    server.dispatch(&client, &ans_frame).await.unwrap();
    assert_eq!(voice.st.lock().unwrap().answers.len(), 1);

    // Unknown peer in WebRTC answer is rejected.
    let bad_ans = encode(
        MSG_WEBRTC_ANSWER,
        &WebRTCAnswer {
            sdp: "v=0".to_string(),
            peer: PEER_NATIVE.to_string(),
        },
    )
    .unwrap();
    server.dispatch(&client, &bad_ans).await.unwrap();
    let err_f = read_next_frame(&mut reader).await;
    assert_eq!(err_f.msg_type, MSG_ERROR.raw());
    let err: WireError = decode(Some(&err_f)).unwrap();
    assert_eq!(err.code, ERR_CODE_MALFORMED);

    // 3) ICE candidate routed to native peer ID when peer == "native".
    let native_ice = encode(
        MSG_ICE_CANDIDATE,
        &IceCandidate {
            candidate: "cand-native".to_string(),
            sdp_mid: "0".to_string(),
            sdp_mline_index: 1,
            peer: PEER_NATIVE.to_string(),
        },
    )
    .unwrap();
    server.dispatch(&client, &native_ice).await.unwrap();
    let recorded_ice = voice.st.lock().unwrap().ice.clone();
    assert_eq!(recorded_ice.len(), 1);
    assert_eq!(recorded_ice[0].0, native_peer_id("c1"));

    // 4) Native media peer offer + empty SDP close.
    let native_offer = encode(
        MSG_WEBRTC_OFFER,
        &WebRTCOffer {
            sdp: "v=0-native".to_string(),
            peer: PEER_NATIVE.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &native_offer).await.unwrap();
    let nat_reply = read_next_frame(&mut reader).await;
    assert_eq!(nat_reply.msg_type, MSG_WEBRTC_ANSWER.raw());
    let nat_ans: WebRTCAnswer = decode(Some(&nat_reply)).unwrap();
    assert_eq!(nat_ans.peer, PEER_NATIVE);
    assert_eq!(nat_ans.sdp, "v=0-native-answer-c1");

    let native_close = encode(
        MSG_WEBRTC_OFFER,
        &WebRTCOffer {
            sdp: String::new(),
            peer: PEER_NATIVE.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &native_close).await.unwrap();
    assert_eq!(
        voice.st.lock().unwrap().native_closed,
        vec!["c1".to_string()]
    );

    // 5) OfferCollision returns ERR_CODE_UNAVAILABLE; PeerReset returns DispatchError.
    voice.st.lock().unwrap().offer_err = Some(VoiceBackendError::OfferCollision);
    let col_frame = encode(
        MSG_WEBRTC_OFFER,
        &WebRTCOffer {
            sdp: "v=0-collide".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &col_frame).await.unwrap();
    let col_err: WireError = decode(Some(&read_next_frame(&mut reader).await)).unwrap();
    assert_eq!(col_err.code, ERR_CODE_UNAVAILABLE);

    voice.st.lock().unwrap().offer_err = Some(VoiceBackendError::PeerReset);
    let reset_res = server.dispatch(&client, &col_frame).await;
    assert!(matches!(reset_res, Err(DispatchError::Protocol(_))));
}

#[tokio::test]
async fn audio_state_voice_queue_position_priority_and_connecting() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Voice"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let audit = MemAudit::new();
    let voice = MockVoice::new();

    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let deps = Deps {
        state: Some(Arc::clone(&state)),
        broadcast: Some(bc.clone()),
        authority: Some(authority),
        audit: Some(audit.clone()),
        extension_dispatcher: Some(ext.clone()),
        ..Default::default()
    };
    let server = TcpServer::new(Config::default(), deps);
    let (member, mut member_rd, mut member_rx) =
        make_client(&state, &bc, "c-mem", "u-mem", "Member", 3, 1);
    let (moderator, mut mod_rd, _mod_rx) = make_client(&state, &bc, "c-mod", "u-mod", "Mod", 2, 1);

    // Self audio state: deafened forces muted=true, broadcasts once, repeat does not rebroadcast.
    let f1 = encode(
        MSG_AUDIO_STATE_SET,
        &AudioStateSet {
            muted: false,
            deafened: true,
        },
    )
    .unwrap();
    server.dispatch(&member, &f1).await.unwrap();
    let saved: AudioStateSaved = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert!(saved.muted && saved.deafened);
    let ev = member_rx
        .try_recv()
        .expect("expected audio_state_changed broadcast");
    assert!(String::from_utf8_lossy(&ev).contains(EVENT_AUDIO_STATE_CHANGED));

    server.dispatch(&member, &f1).await.unwrap();
    let _saved2: AudioStateSaved = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert!(
        member_rx.try_recv().is_err(),
        "repeat audio state must not rebroadcast"
    );

    // Voice queue: member raises hand, moderator advances with "next" (result redacts client_id).
    let raise = encode(
        MSG_VOICE_QUEUE_REQUEST,
        &VoiceQueueRequest {
            action: "raise".to_string(),
            channel_id: 1,
            client_id: String::new(),
        },
    )
    .unwrap();
    server.dispatch(&member, &raise).await.unwrap();
    let res: VoiceQueueResult = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert_eq!(res.action, "raise");
    assert_eq!(res.client_id, "c-mem");
    let qev = member_rx.try_recv().expect("expected voice_queue_changed");
    assert!(String::from_utf8_lossy(&qev).contains(EVENT_VOICE_QUEUE_CHANGED));

    // Member cannot moderate queue (lacks MuteMembers).
    let unauth_next = encode(
        MSG_VOICE_QUEUE_REQUEST,
        &VoiceQueueRequest {
            action: "next".to_string(),
            channel_id: 1,
            client_id: String::new(),
        },
    )
    .unwrap();
    server.dispatch(&member, &unauth_next).await.unwrap();
    let err: WireError = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Moderator advances queue -> succeeds, audits, and redacts chosen client_id.
    server.dispatch(&moderator, &unauth_next).await.unwrap();
    let next_res: VoiceQueueResult = decode(Some(&read_next_frame(&mut mod_rd).await)).unwrap();
    assert_eq!(next_res.action, "next");
    assert!(
        next_res.client_id.is_empty(),
        "next must redact chosen client_id"
    );
    assert!(state.get_client("c-mem").unwrap().hand_called);
    assert!(
        audit
            .list()
            .iter()
            .any(|(_, act, ..)| act == "voice_queue_moderated")
    );
    assert!(same_voice_queue(
        &state.channel_members(1),
        &state.channel_members(1),
        1
    ));

    // Position update + 150ms throttle + invalid position rejected.
    let bad_pos = encode(
        MSG_POSITION_UPDATE,
        &PositionUpdate {
            channel_id: 1,
            context: String::new(),
            x: 1.0,
            y: 2.0,
            z: 3.0,
        },
    )
    .unwrap();
    server.dispatch(&member, &bad_pos).await.unwrap();
    let perr: WireError = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert_eq!(perr.code, ERR_CODE_MALFORMED);

    while member_rx.try_recv().is_ok() {}
    let good_pos = encode(
        MSG_POSITION_UPDATE,
        &PositionUpdate {
            channel_id: 1,
            context: "game-1".to_string(),
            x: 10.0,
            y: 20.0,
            z: 30.0,
        },
    )
    .unwrap();
    server.dispatch(&member, &good_pos).await.unwrap();
    let pos_ev = member_rx.try_recv().expect("expected position event");
    assert!(String::from_utf8_lossy(&pos_ev).contains("game-1"));
    // Immediate second position within 150ms is silently throttled.
    server.dispatch(&member, &good_pos).await.unwrap();
    assert!(member_rx.try_recv().is_err());

    // Priority speaker & screen share with ack_requested.
    let ps = encode(
        MSG_PRIORITY_SPEAKER,
        &PrioritySpeaker {
            active: true,
            ack_requested: true,
        },
    )
    .unwrap();
    server.dispatch(&member, &ps).await.unwrap();
    let ack: MediaControlSaved = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert_eq!(ack.operation, MSG_PRIORITY_SPEAKER);
    assert!(ack.active);
    assert!(state.get_client("c-mem").unwrap().priority_speaker);

    let ss = encode(
        MSG_SCREEN_SHARE,
        &ScreenShare {
            active: true,
            max_height: 1080,
            ack_requested: true,
        },
    )
    .unwrap();
    server.dispatch(&member, &ss).await.unwrap();
    let sack: MediaControlSaved = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert_eq!(sack.operation, MSG_SCREEN_SHARE);
    assert_eq!(sack.max_height, 1080);
    assert!(state.get_client("c-mem").unwrap().sharing);

    // Video quality global + per-stream with ack.
    let vq = encode(
        MSG_VIDEO_QUALITY,
        &VideoQuality {
            quality: "high".to_string(),
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&member, &vq).await.unwrap();
    let vack: MediaControlSaved = decode(Some(&read_next_frame(&mut member_rd).await)).unwrap();
    assert_eq!(vack.operation, MSG_VIDEO_QUALITY);
    assert_eq!(vack.quality, "high");

    // VoiceConnecting indicator + grace expiry + TreeSnapshot decoration.
    let connecting = VoiceConnecting::new();
    connecting.mark_with_grace(&server, "c-mem", true, Duration::from_millis(40));
    assert!(connecting.is_connecting("c-mem"));
    let mut snap = TreeSnapshot {
        root_channels: vec![ChannelNode {
            clients: vec![ClientInfo {
                client_id: "c-mem".to_string(),
                channel_id: 1,
                ..Default::default()
            }],
            ..Default::default()
        }],
        ..Default::default()
    };
    connecting.decorate(&mut snap);
    assert!(snap.root_channels[0].clients[0].connecting);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!connecting.is_connecting("c-mem"));

    // on_speaking_changed emits speaking_changed + directed whisper event.
    while member_rx.try_recv().is_ok() {}
    state.set_audio_state("c-mod", false, false);
    voice.st.lock().unwrap().whisper_targets.insert(
        "c-mod".to_string(),
        vec!["c-mem".to_string(), "c-mod".to_string()],
    );
    ext.voice_state()
        .on_speaking_changed(&server, Some(voice.as_ref()), "c-mod", true);
    let mut saw_speaking = false;
    let mut saw_whisper = false;
    while let Ok(raw) = member_rx.try_recv() {
        let txt = String::from_utf8_lossy(&raw);
        if txt.contains(EVENT_SPEAKING_CHANGED) {
            saw_speaking = true;
        }
        if txt.contains(EVENT_WHISPER) {
            saw_whisper = true;
        }
    }
    assert!(saw_speaking && saw_whisper);

    // resolve_talk busy-gate caching: reuse ONLY on Busy, clear & deny on Unavailable/closed.
    let mut last: Option<TalkDecision> = None;
    assert!(resolve_talk(&mut last, 1, true, None));
    assert!(resolve_talk(
        &mut last,
        1,
        false,
        Some(&noxa_authorization::Error::Busy)
    ));
    assert!(!resolve_talk(
        &mut last,
        2,
        false,
        Some(&noxa_authorization::Error::Busy)
    ));
    assert!(!resolve_talk(
        &mut last,
        1,
        false,
        Some(&noxa_authorization::Error::Unavailable(None))
    ));
    assert!(last.is_none());
    assert!(resolve_talk(&mut last, 1, true, None));
    assert!(!resolve_talk(
        &mut last,
        1,
        false,
        Some(&noxa_authorization::Error::RoleForbidden)
    ));
    assert!(last.is_none());
}

// ===========================================================================
// 2. Media E2EE, Media Seats, Recording Notice & Media Limits
// ===========================================================================

#[tokio::test]
async fn media_e2ee_seats_and_recording_notice() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Encrypted"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let audit = MemAudit::new();
    let voice = MockVoice::new();
    let recorder = MockRecorder::new();
    let lifecycle: Arc<dyn ChannelLifecycleBackend> = Arc::new(StateChannelLifecycle {
        state: Arc::clone(&state),
    });

    let e2ee = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        Some(recorder.clone()),
        Some(lifecycle.clone()),
        None,
        None,
        None,
        e2ee.clone(),
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let deps = Deps {
        state: Some(Arc::clone(&state)),
        broadcast: Some(bc.clone()),
        authority: Some(authority),
        audit: Some(audit.clone()),
        extension_dispatcher: Some(ext.clone()),
        ..Default::default()
    };
    let server = TcpServer::new(Config::default(), deps);
    let (client, mut rd, mut rx) = make_client(&state, &bc, "c1", "u-alice", "Alice", 2, 1);

    // Outdated client offer without MEDIA_E2EE_VERSION rejected.
    let old_offer = encode(
        MSG_WEBRTC_OFFER,
        &WebRTCOffer {
            sdp: "v=0".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &old_offer).await.unwrap();
    let err: WireError = decode(Some(&read_next_frame(&mut rd).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);
    assert!(err.message.starts_with(MEDIA_E2EE_REASON_CLIENT_OUTDATED));

    // Invisible client rejected.
    state.set_status("c1", "invisible", "");
    let v1_offer = encode(
        MSG_WEBRTC_OFFER,
        &WebRTCOffer {
            sdp: "v=0".to_string(),
            media_e2ee: MEDIA_E2EE_VERSION.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &v1_offer).await.unwrap();
    let err: WireError = decode(Some(&read_next_frame(&mut rd).await)).unwrap();
    assert!(err.message.starts_with(MEDIA_E2EE_REASON_INVISIBLE));
    state.set_status("c1", "online", "");

    // Keyless guest rejected with MEDIA_E2EE_REASON_KEYLESS_GUEST.
    let (guest, mut grd, _) = make_client(&state, &bc, "cg", "guest:123", "Guest", 0, 1);
    guest.set_device_id("");
    server.dispatch(&guest, &v1_offer).await.unwrap();
    let gerr: WireError = decode(Some(&read_next_frame(&mut grd).await)).unwrap();
    assert!(gerr.message.starts_with(MEDIA_E2EE_REASON_KEYLESS_GUEST));

    // Valid E2EE offer succeeds, takes a seat, and announces media_device_changed.
    server.dispatch(&client, &v1_offer).await.unwrap();
    let ans: WebRTCAnswer = decode(Some(&read_next_frame(&mut rd).await)).unwrap();
    assert_eq!(ans.sdp, "v=0-answer-c1");
    assert_eq!(ext.seats().seat("c1"), 1);
    let dev_ev = rx.try_recv().expect("expected media_device_changed");
    assert!(String::from_utf8_lossy(&dev_ev).contains(EVENT_MEDIA_DEVICE_CHANGED));

    // E2EE blocks whisper, preview upload, and server recording start.
    let wh = encode(
        MSG_WHISPER_SET,
        &WhisperSet {
            active: true,
            channel_ids: vec![1],
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &wh).await.unwrap();
    let werr: WireError = decode(Some(&read_next_frame(&mut rd).await)).unwrap();
    assert!(werr.message.starts_with(MEDIA_E2EE_REASON_WHISPER));

    let prev = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "preview_upload".to_string(),
            slot: SLOT_SCREEN.to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&client, &prev).await.unwrap();
    let perr: WireError = decode(Some(&read_next_frame(&mut rd).await)).unwrap();
    assert!(perr.message.starts_with(MEDIA_E2EE_REASON_PREVIEW));

    let rec_start = encode(
        MSG_RECORDING_CONTROL,
        &RecordingControl {
            channel_id: 1,
            action: "start".to_string(),
        },
    )
    .unwrap();
    server.dispatch(&client, &rec_start).await.unwrap();
    let rerr: WireError = decode(Some(&read_next_frame(&mut rd).await)).unwrap();
    assert!(rerr.message.starts_with(MEDIA_E2EE_REASON_RECORDING));

    // E2EE codec filter keeps VP8, strips H264 without MEDIA_E2EE_CODEC_VERSION, keeps H264 with it, zeroes HEVC.
    let mut ctrl = VideoStreamControl {
        codecs: vec!["vp8".to_string(), "h264".to_string(), "h265".to_string()],
        hevc_level_id: 120,
        ..Default::default()
    };
    e2ee.filter_codecs(&mut ctrl);
    assert_eq!(ctrl.codecs, vec!["vp8".to_string()]);
    assert_eq!(ctrl.hevc_level_id, 0);

    let mut ctrl2 = VideoStreamControl {
        codecs: vec!["vp8".to_string(), "h264".to_string()],
        encrypted_codecs: MEDIA_E2EE_CODEC_VERSION.to_string(),
        ..Default::default()
    };
    e2ee.filter_codecs(&mut ctrl2);
    assert_eq!(ctrl2.codecs, vec!["vp8".to_string(), "h264".to_string()]);

    // MediaSeats 64-seat cap, dead-session replacement, carry, park, undo.
    let seats = MediaSeats::new();
    for i in 0..MEDIA_E2EE_MAX_VOICE {
        let id = format!("m-{i}");
        let res = seats.take(
            10,
            &id,
            MediaSeatId {
                principal: id.clone(),
                device: format!("d-{i}"),
            },
            MEDIA_E2EE_MAX_VOICE,
            None,
        );
        assert!(res.is_some());
    }
    assert_eq!(seats.others(10, ""), MEDIA_E2EE_MAX_VOICE);
    // 65th distinct live session refused.
    assert!(
        seats
            .take(
                10,
                "m-extra",
                MediaSeatId {
                    principal: "extra".to_string(),
                    device: "d-extra".to_string(),
                },
                MEDIA_E2EE_MAX_VOICE,
                None,
            )
            .is_none()
    );
    // Reconnect of dead m-0 replaces its seat even at full capacity!
    let dead_live = |id: &str| id != "m-0";
    let (undo, replaced) = seats
        .take(
            10,
            "m-0-new",
            MediaSeatId {
                principal: "m-0".to_string(),
                device: "d-0".to_string(),
            },
            MEDIA_E2EE_MAX_VOICE,
            Some(&dead_live),
        )
        .expect("dead session should be replaced");
    assert_eq!(replaced, vec!["m-0".to_string()]);
    assert_eq!(seats.seat("m-0-new"), 10);
    undo.undo();
    assert_eq!(seats.seat("m-0-new"), 0);

    // Park & carry.
    seats.park("m-1");
    assert_eq!(seats.seat("m-1"), 0);
    let (_u2, _) = seats
        .carry(20, "m-1", None, MEDIA_E2EE_MAX_VOICE, None)
        .unwrap();
    assert_eq!(seats.seat("m-1"), 20);
    seats.park_from("m-1", 10); // wrong channel -> keeps 20
    assert_eq!(seats.seat("m-1"), 20);
    seats.park_from("m-1", 20);
    assert_eq!(seats.seat("m-1"), 0);
    assert_eq!(
        noxa_netproto::MediaE2eeChannelFull.to_string(),
        format!("{MEDIA_E2EE_REASON_CHANNEL_FULL}: this encrypted voice channel is full")
    );

    // Disabled E2EE directory returns MEDIA_E2EE_REASON_UNAVAILABLE.
    let disabled_dir = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: false,
        olm_directory_available: false,
    };
    let rej = disabled_dir
        .offer_rejection(
            &server,
            &client,
            &WebRTCOffer {
                media_e2ee: MEDIA_E2EE_VERSION.to_string(),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(rej.starts_with(MEDIA_E2EE_REASON_UNAVAILABLE));

    // Recording control + RecordingNoticeManager on non-E2EE server.
    let ext_plain = MediaExtension::builder().build_with(
        Some(voice.clone()),
        Some(recorder.clone()),
        Some(lifecycle.clone()),
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let srv_plain = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(Arc::new(StaticRoleAuthority::new(full_role_policy(
                1, 2, 3,
            )))),
            audit: Some(audit.clone()),
            extension_dispatcher: Some(ext_plain.clone()),
            ..Default::default()
        },
    );
    let (owner_c, owner_rd, _rx2) = make_client(&state, &bc, "c-own", "u-own", "Owner", 1, 1);
    let (mod_c, mut mod_rd2, _rx3) = make_client(&state, &bc, "c-m2", "u-m2", "Mod2", 2, 1);

    srv_plain.dispatch(&owner_c, &rec_start).await.unwrap();
    assert!(state.get_channel(1).unwrap().recording);
    assert!(ext_plain.recordings().has_active_notice(1));

    // Moderator (lower rank than owner) cannot stop owner's recording.
    let rec_stop = encode(
        MSG_RECORDING_CONTROL,
        &RecordingControl {
            channel_id: 1,
            action: "stop".to_string(),
        },
    )
    .unwrap();
    srv_plain.dispatch(&mod_c, &rec_stop).await.unwrap();
    let stop_err: WireError = decode(Some(&read_next_frame(&mut mod_rd2).await)).unwrap();
    assert_eq!(stop_err.code, ERR_CODE_PERMISSION_DENIED);

    // Async capture completion clears recording state automatically.
    recorder.finish_capture(1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!state.get_channel(1).unwrap().recording);
    assert!(!ext_plain.recordings().has_active_notice(1));

    // Verify shutdown incomplete audit when capture does not finish.
    let mgr = RecordingNoticeManager::new();
    let (_tx_hold, rx_hold) = tokio::sync::oneshot::channel::<()>();
    {
        let _g = mgr.lock_handle().lock().await;
        mgr.start_notice(&srv_plain, 1, "u-own".to_string(), Some(rx_hold))
            .await;
    }
    mgr.signal_shutdown();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        audit
            .list()
            .iter()
            .any(|(_, act, ..)| act == "recording_cleanup_incomplete")
    );
    let _ = owner_rd;
}

#[tokio::test]
async fn media_limits_commit_management_and_publication() {
    let state = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let audit = MemAudit::new();
    let settings = MemSettings::new();
    let committer = MockLimitsCommitter::new();
    let ext = MediaExtension::builder().build_with(
        None,
        None,
        None,
        Some(committer.clone()),
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            audit: Some(audit.clone()),
            settings: Some(settings.clone()),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    let (owner, mut own_rd, _rx) = make_client(&state, &bc, "c-owner", "u-own", "Owner", 1, 0);
    let (member, mut mem_rd, _mrx) = make_client(&state, &bc, "c-mem", "u-mem", "Mem", 3, 0);

    // Auth response stamps initial limits and marks client ready.
    ext.media_limits()
        .write_authentication_response(
            &server,
            &owner,
            AuthResponse {
                ok: true,
                client_id: "c-owner".to_string(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let auth_f = read_next_frame(&mut own_rd).await;
    assert_eq!(auth_f.msg_type, MSG_AUTH_RESPONSE.raw());
    let auth_r: AuthResponse = decode(Some(&auth_f)).unwrap();
    assert!(auth_r.media_limits.is_some());

    // Member lacks ManageServer -> denied.
    let set_req = encode(
        MSG_MEDIA_LIMITS_SET,
        &MediaLimitsSet {
            video_max_bitrate: Some(4_000_000),
            video_max_width: Some(1920),
            video_max_height: Some(1080),
        },
    )
    .unwrap();
    server.dispatch(&member, &set_req).await.unwrap();
    let err: WireError = decode(Some(&read_next_frame(&mut mem_rd).await)).unwrap();
    assert_eq!(err.code, ERR_CODE_PERMISSION_DENIED);

    // Owner updates limits -> persists, commits, increments revision, audits, replies saved.
    server.dispatch(&owner, &set_req).await.unwrap();
    let saved_f = read_next_frame(&mut own_rd).await;
    assert_eq!(saved_f.msg_type, MSG_MEDIA_LIMITS_SAVED.raw());
    let saved: MediaLimitsSaved = decode(Some(&saved_f)).unwrap();
    assert_eq!(saved.revision, 1);
    assert_eq!(saved.limits.video_max_bitrate, 4_000_000);
    assert_eq!(saved.limits.video_max_width, 1920);
    assert_eq!(saved.limits.video_max_height, 1080);
    assert_eq!(committer.committed.lock().unwrap().len(), 1);
    assert_eq!(
        settings
            .values
            .lock()
            .unwrap()
            .get("video_max_bitrate")
            .map(String::as_str),
        Some("4000000")
    );
    assert!(
        audit
            .list()
            .iter()
            .any(|(_, act, ..)| act == "media_limits_set")
    );

    // write_current_media_limits sends MsgMediaLimitsChanged.
    ext.media_limits()
        .write_current_media_limits(&server, &owner)
        .await
        .unwrap();
    let changed_f = read_next_frame(&mut own_rd).await;
    assert_eq!(changed_f.msg_type, MSG_MEDIA_LIMITS_CHANGED.raw());
    let changed: MediaLimitsChanged = decode(Some(&changed_f)).unwrap();
    assert_eq!(changed.revision, 1);

    // Failed persistence does not advance revision.
    *settings.fail_save.lock().unwrap() = true;
    let set_req2 = encode(
        MSG_MEDIA_LIMITS_SET,
        &MediaLimitsSet {
            video_max_bitrate: Some(2_000_000),
            video_max_width: Some(1280),
            video_max_height: Some(720),
        },
    )
    .unwrap();
    server.dispatch(&owner, &set_req2).await.unwrap();
    let err2: WireError = decode(Some(&read_next_frame(&mut own_rd).await)).unwrap();
    assert_eq!(err2.code, ERR_CODE_UNAVAILABLE);
    assert_eq!(ext.media_limits().snapshot(&server).revision, 1);

    // Delivery timeout expires stalled client connection.
    assert!(
        ext.media_limits()
            .begin_delivery(&owner, 2, Duration::from_millis(30))
    );
    assert_eq!(ext.media_limits().pending_revision("c-owner"), 2);
    tokio::time::sleep(Duration::from_millis(70)).await;
    assert!(owner.is_closed());
    assert!(MEDIA_LIMITS_NOTIFICATION.contains("_media_limits_changed"));
}

// ===========================================================================
// 3. Video Streams, Telemetry & Operator Diagnostics (Voice, Stream, Route, Timing)
// ===========================================================================

#[tokio::test]
async fn video_streams_and_all_diagnostics_endpoints() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "StreamRoom"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();

    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    let (pub_c, mut pub_rd, mut pub_rx) =
        make_client(&state, &bc, "c-pub", "u-pub", "Publisher", 3, 1);
    let (sub_c, mut sub_rd, _sub_rx) =
        make_client(&state, &bc, "c-sub", "u-sub", "Subscriber", 3, 1);

    // Publish screen in "source" mode with H265 + level.
    let pub_frame = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "publish".to_string(),
            slot: SLOT_SCREEN.to_string(),
            active: true,
            quality_mode: "source".to_string(),
            codecs: vec!["h265".to_string()],
            hevc_level_id: 120,
            codec_revision: 2,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&pub_c, &pub_frame).await.unwrap();
    let pub_res: VideoStreamResult = decode(Some(&read_next_frame(&mut pub_rd).await)).unwrap();
    assert_eq!(pub_res.action, "publish");
    assert_eq!(pub_res.generation, 1);
    assert_eq!(pub_res.quality_mode, "source");
    assert_eq!(pub_res.codec, "h265");
    assert_eq!(pub_res.hevc_level_id, 120);
    assert_eq!(pub_res.codec_revision, 2);
    assert!(state.get_client("c-pub").unwrap().sharing);

    // Watch triggers stream_watch_started AND stream_upload_changed for source-mode publisher.
    let watch_frame = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "watch".to_string(),
            publisher_id: "c-pub".to_string(),
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            revision: 1,
            session: 7,
            active: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&sub_c, &watch_frame).await.unwrap();
    let wres: VideoStreamResult = decode(Some(&read_next_frame(&mut sub_rd).await)).unwrap();
    assert_eq!(wres.action, "watch");
    let mut saw_started = false;
    let mut saw_upload = false;
    while let Ok(raw) = pub_rx.try_recv() {
        let txt = String::from_utf8_lossy(&raw);
        if txt.contains(EVENT_STREAM_WATCH_STARTED) {
            saw_started = true;
        }
        if txt.contains(EVENT_STREAM_UPLOAD_CHANGED) {
            saw_upload = true;
        }
    }
    assert!(saw_started && saw_upload);

    // Preview upload & fetch.
    let up = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "preview_upload".to_string(),
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            jpeg: vec![0xff, 0xd8, 0xff, 0xd9],
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&pub_c, &up).await.unwrap();
    let _up_res: VideoStreamResult = decode(Some(&read_next_frame(&mut pub_rd).await)).unwrap();

    let get_prev = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "preview".to_string(),
            publisher_id: "c-pub".to_string(),
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&sub_c, &get_prev).await.unwrap();
    let prev_res: VideoStreamResult = decode(Some(&read_next_frame(&mut sub_rd).await)).unwrap();
    assert_eq!(prev_res.jpeg, vec![0xff, 0xd8, 0xff, 0xd9]);
    assert_eq!(prev_res.preview_at, 123456);

    // Keyframe & receiver_reset.
    let kf = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "keyframe".to_string(),
            publisher_id: "c-pub".to_string(),
            slot: SLOT_SCREEN.to_string(),
            active: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&sub_c, &kf).await.unwrap();
    let _kf_res: VideoStreamResult = decode(Some(&read_next_frame(&mut sub_rd).await)).unwrap();
    assert_eq!(voice.st.lock().unwrap().keyframes.len(), 1);

    let rr = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "receiver_reset".to_string(),
            publisher_id: "c-pub".to_string(),
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            session: 7,
            revision: 3,
            active: true,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&sub_c, &rr).await.unwrap();
    let _rr_res: VideoStreamResult = decode(Some(&read_next_frame(&mut sub_rd).await)).unwrap();
    assert_eq!(voice.st.lock().unwrap().resets.len(), 1);

    // List filters out invisible viewers from non-admin recipients.
    state.set_status("c-sub", "invisible", "");
    voice.st.lock().unwrap().publications[0].viewers =
        vec!["c-sub".to_string(), "c-pub".to_string()];
    let list_f = encode(
        MSG_VIDEO_STREAM_CONTROL,
        &VideoStreamControl {
            action: "list".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&pub_c, &list_f).await.unwrap();
    let list_res: VideoStreamResult = decode(Some(&read_next_frame(&mut pub_rd).await)).unwrap();
    assert_eq!(list_res.streams[0].viewers, vec!["c-pub".to_string()]);
    state.set_status("c-sub", "online", "");

    // Voice telemetry validation, channel conflict, and correlation.
    let bad_tel = encode(
        MSG_VOICE_TELEMETRY,
        &VoiceTelemetry {
            session_id: "sess-1".to_string(),
            channel_id: 99, // wrong channel
            connection_state: "connected".to_string(),
            output_state: "running".to_string(),
            volume: 100,
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&pub_c, &bad_tel).await.unwrap();
    let cerr: WireError = decode(Some(&read_next_frame(&mut pub_rd).await)).unwrap();
    assert_eq!(cerr.code, ERR_CODE_CONFLICT);

    let good_tel = encode(
        MSG_VOICE_TELEMETRY,
        &VoiceTelemetry {
            session_id: "sess-1".to_string(),
            channel_id: 1,
            connection_state: "connected".to_string(),
            output_state: "running".to_string(),
            volume: 100,
            rtt_ms: Some(18.5),
            senders: vec![VoiceSenderDiagnostics {
                ssrc: 1001,
                packets_sent: Some(50.0),
                ..Default::default()
            }],
            tracks: vec![VoiceReceiverDiagnostics {
                ssrc: Some(2002),
                track_id: "trk-1".to_string(),
                loss_percent: Some(1.5),
                ..Default::default()
            }],
            video_senders: vec![VideoSenderDiagnostics {
                ssrc: 3003,
                rid: "f".to_string(),
                slot: SLOT_SCREEN.to_string(),
                generation: 1,
                width: Some(1920.0),
                height: Some(1080.0),
                ..Default::default()
            }],
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&pub_c, &good_tel).await.unwrap();

    // attach_video_sender_report matches generation/slot/ssrc/rid.
    let mut sdiag = VideoStreamDiagnostics {
        publisher_id: "c-pub".to_string(),
        slot: SLOT_SCREEN.to_string(),
        generation: 1,
        session: 7,
        layers: vec![VideoStreamLayerDiagnostics {
            rid: "f".to_string(),
            ssrc: 3003,
            started_at: 100,
            ..Default::default()
        }],
        ..Default::default()
    };
    let now = SystemTime::now();
    attach_video_sender_report(
        &mut sdiag,
        &[VideoSenderDiagnostics {
            ssrc: 3003,
            rid: "f".to_string(),
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            ..Default::default()
        }],
        now,
        now,
    );
    assert_eq!(sdiag.sender_report.as_ref().unwrap().rows.len(), 1);

    // correlate_voice_path links receiver + ingress + publisher sender.
    let path = VoiceMediaPath {
        publisher_id: "c-pub".to_string(),
        slot: "mic".to_string(),
        output_ssrc: 2002,
        ingress: Some(VoiceIngressDiagnostics {
            ssrc: 1001,
            started_at: 500,
            stale: false,
            ..Default::default()
        }),
    };
    let correlated = correlate_voice_path(
        Some(&VoiceReceiverDiagnostics {
            ssrc: Some(2002),
            track_id: "trk-1".to_string(),
            ..Default::default()
        }),
        1000,
        &path,
        Some(&noxa_netproto::VoiceClientReport {
            received_at: 1000,
            age_ms: 50,
            stale: false,
            report: VoiceTelemetry {
                senders: vec![VoiceSenderDiagnostics {
                    ssrc: 1001,
                    ..Default::default()
                }],
                ..Default::default()
            },
        }),
    );
    assert!(correlated.receiver.is_some());
    assert!(correlated.sender.is_some());
    assert_eq!(correlated.sender_age_ms, Some(50));

    // HTTP query validation for operator streams, route, timing, and voice diagnostics.
    assert_eq!(
        stream_operator_filter("publisher_id=c-pub"),
        Some(("c-pub".to_string(), String::new()))
    );
    assert!(stream_operator_filter("publisher_id=a&nickname=b").is_none());
    assert!(stream_operator_filter("unknown=1").is_none());

    let token_hex = "a".repeat(64);
    let rq =
        format!("publisher_id=c-pub&slot=screen&generation=1&ssrc=3003&route_token={token_hex}");
    let parsed_route = stream_route_query(&rq).expect("valid route query");
    assert_eq!(parsed_route.ssrc, 3003);
    assert!(stream_route_query("publisher_id=c-pub&slot=screen&generation=01&ssrc=3003").is_none());
    assert!(
        stream_route_query("publisher_id=c-pub&slot=screen&generation=1&ssrc=3003&route_token=bad")
            .is_none()
    );

    let tq = format!("{rq}&peer_id=peer-1&ingress_started_at=1700000000000");
    let parsed_timing = stream_timing_query(&tq).expect("valid timing query");
    assert_eq!(parsed_timing.peer_id, "peer-1");
    assert!(
        stream_timing_query(
            "publisher_id=c-pub&slot=screen&generation=1&ssrc=3003&peer_id=p&ingress_started_at=100"
        )
        .is_none()
    );

    // Direct loopback check blocks proxy headers and remote IPs.
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let remote = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    assert!(is_direct_loopback(loopback, &HashMap::new()));
    assert!(!is_direct_loopback(remote, &HashMap::new()));
    let mut fwd = HashMap::new();
    fwd.insert("X-Forwarded-For".to_string(), "127.0.0.1".to_string());
    assert!(!is_direct_loopback(loopback, &fwd));

    // Timing HTTP rejects POST without X-NoXa-Diagnostic header, and non-loopback with 403.
    let resp_403 = handle_stream_timing_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        remote,
        "GET",
        &tq,
        &HashMap::new(),
        0,
    );
    assert_eq!(resp_403.status, 403);

    let resp_400 = handle_stream_timing_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        loopback,
        "POST",
        &tq,
        &HashMap::new(),
        0,
    );
    assert_eq!(resp_400.status, 400);

    // Operator diagnostics HTTP method/filter/enrichment checks.
    voice.st.lock().unwrap().operator_diag = Some(VideoOperatorDiagnostics {
        sampled_at: 999,
        publications: vec![VideoOperatorPublication {
            publisher_id: "c-pub".to_string(),
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            channel_id: 1,
            viewers: vec![VideoOperatorViewer {
                client_id: "c-sub".to_string(),
                ..Default::default()
            }],
            ..Default::default()
        }],
        truncated: false,
    });
    let empty_hdrs = HashMap::new();
    let op_resp = handle_stream_operator_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "GET",
        "",
        &empty_hdrs,
    );
    assert_eq!(op_resp.status, 200);
    assert_eq!(op_resp.cache_control, "no-store");
    let route_405 = handle_stream_route_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "POST",
        &rq,
        &empty_hdrs,
    );
    assert_eq!(route_405.status, 405);
    assert_eq!(route_405.cache_control, "no-store");
    let v_405 = handle_voice_diagnostics_http(
        &server,
        ext.voice_state(),
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "POST",
        "",
        "",
        &empty_hdrs,
    );
    assert_eq!(v_405.status, 405);
    assert_eq!(v_405.cache_control, "no-store");
    let v_400 = handle_voice_diagnostics_http(
        &server,
        ext.voice_state(),
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "GET",
        "a",
        "b",
        &empty_hdrs,
    );
    assert_eq!(v_400.status, 400);
    assert_eq!(v_400.cache_control, "no-store");
    let _ = VoiceServerTrack::default();
}

// ===========================================================================
// 4. Managed Relay & Private Calls & MediaExtension Capabilities
// ===========================================================================

#[tokio::test]
async fn managed_relay_refresh_reconcile_and_revoke() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let audit = MemAudit::new();
    let turn = TurnManager::new("noxa.test", 64, 1_000_000);
    turn.register("c-mem", "u-mem");

    let ext = MediaExtension::builder().build();
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let mut cfg = Config::default();
    cfg.turn.uris = vec!["turn:relay.example:3478".to_string()];
    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority.clone()),
            audit: Some(audit.clone()),
            relay: Some(turn.clone()),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    let (member, mut mem_rd, _rx) = make_client(&state, &bc, "c-mem", "u-mem", "Member", 3, 1);

    // Relay eligibility checks.
    let eval = authority.evaluator().unwrap();
    assert!(relay_allowed(&server, &eval, &member));
    let (guest, _grd, _) = make_client(&state, &bc, "c-g", "guest:1", "Guest", 0, 1);
    assert!(!relay_allowed(&server, &eval, &guest));

    // Refresh issues credentials and returns configured TURN URIs.
    let refresh = encode(
        MSG_RELAY_REQUEST,
        &RelayRequest {
            action: "refresh".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&member, &refresh).await.unwrap();
    let resp_f = read_next_frame(&mut mem_rd).await;
    assert_eq!(resp_f.msg_type, MSG_RELAY_RESPONSE.raw());
    let resp: RelayResponse = decode(Some(&resp_f)).unwrap();
    assert_eq!(resp.action, "refresh");
    assert_eq!(resp.generation, 1);
    assert_eq!(resp.ice_servers.len(), 1);
    assert_eq!(
        resp.ice_servers[0].urls,
        vec!["turn:relay.example:3478".to_string()]
    );
    assert!(!resp.ice_servers[0].username.is_empty());

    // Invalid refresh with session_id rejected.
    let bad_ref = encode(
        MSG_RELAY_REQUEST,
        &RelayRequest {
            action: "refresh".to_string(),
            session_id: "c-mem".to_string(),
            all_sessions: false,
        },
    )
    .unwrap();
    server.dispatch(&member, &bad_ref).await.unwrap();
    let rerr: WireError = decode(Some(&read_next_frame(&mut mem_rd).await)).unwrap();
    assert_eq!(rerr.code, ERR_CODE_MALFORMED);

    // Reconcile runs cleanly.
    reconcile_relay(&server, &eval);
}

#[tokio::test]
async fn private_calls_lifecycle_signal_history_and_capabilities() {
    let state = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let call_store = MemCallStore::new();
    let push = MockPushHook::new();
    let voice = MockVoice::new();

    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        Some(call_store.clone()),
        Some(push.clone()),
        MediaE2eeConfig {
            media_e2ee: true,
            olm_admission_enabled: true,
            olm_directory_available: true,
        },
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let turn = TurnManager::new("noxa.test", 32, 1_000_000);
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            relay: Some(turn),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );

    // Verify Wave 6D capability advertisement: HEVC is suppressed while media E2EE is required.
    let caps = ext.capabilities(&server);
    for expected in [
        CAPABILITY_AUDIO_STATE,
        CAPABILITY_VOICE_TELEMETRY,
        CAPABILITY_STREAM_VIDEO_QUALITY,
        CAPABILITY_STREAM_DIAGNOSTICS,
        CAPABILITY_STREAM_SOURCE_QUALITY,
        CAPABILITY_STREAM_CODEC,
        CAPABILITY_STREAM_CODEC_REFRESH,
        CAPABILITY_STREAM_RECEIVER_RECOVERY,
        CAPABILITY_NATIVE_MEDIA_PEER,
        CAPABILITY_MEDIA_E2EE,
        CAPABILITY_MANAGED_RELAY,
    ] {
        assert!(caps.contains(&expected), "missing capability {expected}");
    }
    assert!(
        !caps.contains(&CAPABILITY_STREAM_HEVC),
        "CAPABILITY_STREAM_HEVC must not be advertised while media E2EE is required"
    );

    // UUID helpers & canonical DM key.
    let id = new_uuid_v4().unwrap();
    assert!(is_valid_uuid(&id));
    assert!(!is_valid_uuid("not-a-uuid"));
    let k32 = STANDARD.encode([7u8; 32]);
    assert_eq!(canonical_dm_key(&k32), Some(k32.clone()));
    assert!(canonical_dm_key("too-short").is_none());

    // Push-reachable callee creates an unbound ringing call, accepts, signals, and leaves.
    push.reachable
        .lock()
        .unwrap()
        .insert("u-bob".to_string(), true);

    // Note: `start_private_call` looks up online sessions via `server.all_clients()`,
    // while `handle_private_call` works directly with `client` for caller + push-reachable callee.
    // Let's also seed a group conversation and verify history repair!
    let stale_id = new_uuid_v4().unwrap();
    call_store.saved.lock().unwrap().insert(
        stale_id.clone(),
        CallSession {
            id: stale_id.clone(),
            caller: "u-alice".to_string(),
            created_at: 1000,
            ring_until: 1030,
            ended_at: 0,
            revision: 1,
            participants: vec![
                noxa_netproto::CallParticipant {
                    unique_id: "u-alice".to_string(),
                    client_id: "old-a".to_string(),
                    state: "accepted".to_string(),
                    ..Default::default()
                },
                noxa_netproto::CallParticipant {
                    unique_id: "u-bob".to_string(),
                    client_id: "old-b".to_string(),
                    state: "ringing".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );

    let (alice, mut alice_rd, _arx) = make_client(&state, &bc, "c-a", "u-alice", "Alice", 3, 0);
    let (bob1, mut bob1_rd, mut bob1_rx) = make_client(&state, &bc, "c-b1", "u-bob", "Bob", 2, 0);
    let (bob2, _bob2_rd, _b2rx) = make_client(&state, &bc, "c-b2", "u-bob", "Bob", 2, 0);

    // History repairs stale unended calls (accepted -> left, ringing -> missed) and saves revision 2.
    let hist_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "history".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &hist_req).await.unwrap();
    let hist_res: CallResult = decode(Some(&read_next_frame(&mut alice_rd).await)).unwrap();
    assert_eq!(hist_res.history.len(), 1);
    assert_ne!(hist_res.history[0].ended_at, 0);
    assert_eq!(hist_res.history[0].revision, 2);
    assert_eq!(hist_res.history[0].participants[0].state, "left");
    assert_eq!(hist_res.history[0].participants[1].state, "missed");

    // Invalid history cursor rejected.
    let bad_cur = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "history".to_string(),
            before_id: "bad-cursor".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    server.dispatch(&alice, &bad_cur).await.unwrap();
    let herr: WireError = decode(Some(&read_next_frame(&mut alice_rd).await)).unwrap();
    assert_eq!(herr.code, ERR_CODE_MALFORMED);

    // Start a call via direct auth lookup or group: wire a minimal AuthBackend for Bob lookup.
    struct StaticAuth;
    #[async_trait]
    impl noxa_server::AuthBackend for StaticAuth {
        async fn authenticate_identifier(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<noxa_auth::User>, BackendError> {
            Ok(None)
        }
        async fn authenticate_identity_challenge(
            &self,
            _: &str,
            _: &str,
            _: &[u8],
            _: &[u8],
        ) -> Result<(String, bool), BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_user(&self, unique_id: &str) -> Result<noxa_auth::User, BackendError> {
            if unique_id == "u-bob" {
                Ok(noxa_auth::User {
                    id: 2,
                    unique_id: "u-bob".to_string(),
                    nickname: "Bob".to_string(),
                    display_name: "Bob".to_string(),
                    is_bot: false,
                })
            } else {
                Err(BackendError::UserNotFound)
            }
        }
        async fn lookup_user_by_public_key(
            &self,
            _: &str,
        ) -> Result<noxa_auth::User, BackendError> {
            Err(BackendError::UserNotFound)
        }
        async fn lookup_active_ban(
            &self,
            _: &str,
            _: &str,
        ) -> Result<Option<noxa_auth::Ban>, BackendError> {
            Ok(None)
        }
        async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
            Ok(())
        }
        async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
            Ok(())
        }
        async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
            Ok(String::new())
        }
    }

    let srv2 = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(Arc::new(StaticAuth)),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(Arc::new(StaticRoleAuthority::new(full_role_policy(
                1, 2, 3,
            )))),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );

    let start_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "u-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    srv2.dispatch(&alice, &start_req).await.unwrap();
    let start_res: CallResult = decode(Some(&read_next_frame(&mut alice_rd).await)).unwrap();
    let call = start_res.call.expect("started call");
    assert_eq!(call.caller, "u-alice");
    assert_eq!(call.participants.len(), 2);
    assert_eq!(call.participants[1].state, "ringing");
    assert!(
        call.participants[1].client_id.is_empty(),
        "push-reachable callee starts unbound"
    );
    assert!(!push.notified.lock().unwrap().is_empty());

    // Bob's device 1 accepts the unbound ringing call.
    let accept_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "accept".to_string(),
            id: call.id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    srv2.dispatch(&bob1, &accept_req).await.unwrap();
    let acc_res: CallResult = decode(Some(&read_next_frame(&mut bob1_rd).await)).unwrap();
    let accepted_call = acc_res.call.unwrap();
    assert_eq!(accepted_call.participants[1].state, "accepted");
    assert_eq!(accepted_call.participants[1].client_id, "c-b1");
    assert!(!push.cleared.lock().unwrap().is_empty());

    // project_call shows "elsewhere" on Bob's second device.
    let bob2_view = project_call(&accepted_call, &bob2);
    assert_eq!(bob2_view.participants[1].state, CALL_STATE_ELSEWHERE);

    // Alice sends an encrypted call signal (canonical base64 >= 40 raw bytes) -> relayed to bob1.
    let sig_body = STANDARD.encode([0xabu8; 48]);
    let sig_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "signal".to_string(),
            id: call.id.clone(),
            target: "u-bob".to_string(),
            signal: sig_body.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    srv2.dispatch(&alice, &sig_req).await.unwrap();
    let _sig_res: CallResult = decode(Some(&read_next_frame(&mut alice_rd).await)).unwrap();
    let mut saw_sig = false;
    while let Ok(raw) = bob1_rx.try_recv() {
        let txt = String::from_utf8_lossy(&raw);
        if txt.contains(EVENT_PRIVATE_CALL_SIGNAL) && txt.contains(&sig_body) {
            saw_sig = true;
        }
    }
    assert!(saw_sig, "expected encrypted call signal delivered to bob1");

    // Too-short signal (< 40 raw bytes) rejected.
    let short_sig = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "signal".to_string(),
            id: call.id.clone(),
            target: "u-bob".to_string(),
            signal: STANDARD.encode([1u8; 16]),
            ..Default::default()
        },
    )
    .unwrap();
    srv2.dispatch(&alice, &short_sig).await.unwrap();
    let serr: WireError = decode(Some(&read_next_frame(&mut alice_rd).await)).unwrap();
    assert_eq!(serr.code, ERR_CODE_MALFORMED);

    // Disconnect cleanup automatically leaves and ends the call!
    ext.on_client_disconnect(&srv2, "c-b1").await;
    let ended = ext.private_calls().live_call(&call.id).await.unwrap();
    assert_ne!(ended.ended_at, 0);
    assert_eq!(ended.participants[1].state, "left");
    assert_eq!(EVENT_PRIVATE_CALL, "private_call");
    let _ = (
        Conversation::default(),
        ConversationMember::default(),
        SLOT_CAM,
    );
}

// Helper extension on MediaExtensionBuilder for concise test setup.
trait BuilderExt {
    #[allow(clippy::too_many_arguments)]
    fn build_with(
        self,
        voice: Option<Arc<dyn MediaVoiceBackend>>,
        recorder: Option<Arc<dyn MediaRecorderBackend>>,
        channel_lifecycle: Option<Arc<dyn ChannelLifecycleBackend>>,
        limits_committer: Option<Arc<dyn MediaLimitsCommitter>>,
        private_call_store: Option<Arc<dyn PrivateCallStore>>,
        push_hook: Option<Arc<dyn PushNotifyHook>>,
        e2ee: MediaE2eeConfig,
    ) -> Arc<MediaExtension>;
}

impl BuilderExt for noxa_server::MediaExtensionBuilder {
    fn build_with(
        mut self,
        voice: Option<Arc<dyn MediaVoiceBackend>>,
        recorder: Option<Arc<dyn MediaRecorderBackend>>,
        channel_lifecycle: Option<Arc<dyn ChannelLifecycleBackend>>,
        limits_committer: Option<Arc<dyn MediaLimitsCommitter>>,
        private_call_store: Option<Arc<dyn PrivateCallStore>>,
        push_hook: Option<Arc<dyn PushNotifyHook>>,
        e2ee: MediaE2eeConfig,
    ) -> Arc<MediaExtension> {
        self.voice = voice;
        self.recorder = recorder;
        self.channel_lifecycle = channel_lifecycle;
        self.limits_committer = limits_committer;
        self.private_call_store = private_call_store;
        self.push_hook = push_hook;
        self.e2ee = e2ee;
        self.build()
    }
}

#[test]
fn private_calls_manager_constructor_smoke() {
    let mgr = PrivateCallsManager::with_timeouts(Duration::from_secs(1), Duration::from_secs(2));
    mgr.set_dm_key_record("c1", "rec".to_string());
    mgr.clear_dm_key_record("c1");
}

// ===========================================================================
// 5. Wave 6D Adversarial Review Regression Tests (Findings 1–22)
// ===========================================================================

struct MapAuthBackend {
    users: HashMap<String, (noxa_auth::User, String)>,
}

impl MapAuthBackend {
    fn new(entries: Vec<(i64, &str, &str, &str)>) -> Arc<Self> {
        let mut users = HashMap::new();
        for (id, uid, nick, pw) in entries {
            users.insert(
                uid.to_string(),
                (
                    noxa_auth::User {
                        id,
                        unique_id: uid.to_string(),
                        nickname: nick.to_string(),
                        display_name: nick.to_string(),
                        is_bot: false,
                    },
                    pw.to_string(),
                ),
            );
        }
        Arc::new(Self { users })
    }
}

#[async_trait]
impl noxa_server::AuthBackend for MapAuthBackend {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<noxa_auth::User>, BackendError> {
        for (u, pw) in self.users.values() {
            if (u.nickname.eq_ignore_ascii_case(identifier) || u.unique_id == identifier)
                && pw == password
            {
                return Ok(Some(u.clone()));
            }
        }
        Ok(None)
    }
    async fn authenticate_identity_challenge(
        &self,
        _: &str,
        _: &str,
        _: &[u8],
        _: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Err(BackendError::UserNotFound)
    }
    async fn lookup_user(&self, unique_id: &str) -> Result<noxa_auth::User, BackendError> {
        self.users
            .get(unique_id)
            .map(|(u, _)| u.clone())
            .ok_or(BackendError::UserNotFound)
    }
    async fn lookup_user_by_public_key(&self, _: &str) -> Result<noxa_auth::User, BackendError> {
        Err(BackendError::UserNotFound)
    }
    async fn lookup_active_ban(
        &self,
        _: &str,
        _: &str,
    ) -> Result<Option<noxa_auth::Ban>, BackendError> {
        Ok(None)
    }
    async fn bind_public_key(&self, _: i64, _: &str, _: bool) -> Result<(), BackendError> {
        Ok(())
    }
    async fn set_e2e_public_key(&self, _: i64, _: &str) -> Result<(), BackendError> {
        Ok(())
    }
    async fn get_e2e_public_key(&self, _: &str) -> Result<String, BackendError> {
        Ok(String::new())
    }
}

async fn login_external_client(
    server: &Arc<TcpServer>,
    state: &Arc<StateManager>,
    username: &str,
    password: &str,
    channel_id: i64,
) -> (
    Arc<Client>,
    DuplexStream,
    noxa_netproto::AuthResponse,
    tokio::task::JoinHandle<()>,
) {
    let (mut cli, srv_conn) = duplex(65536);
    let srv = Arc::clone(server);
    let handle = tokio::spawn(async move {
        let _ = srv
            .serve_external_conn(
                srv_conn,
                noxa_server::ExternalConnInfo::tcp("127.0.0.1:41000"),
            )
            .await;
    });
    let auth_frame = encode(
        noxa_netproto::MSG_AUTHENTICATE,
        &noxa_netproto::Authenticate {
            client_version: "0.7.1".to_string(),
            authorization_models: vec![noxa_netproto::AUTHORIZATION_MODEL_ROLES_V1.to_string()],
            username: username.to_string(),
            password: password.to_string(),
            x25519_public_key: STANDARD.encode([42u8; 32]),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut cli, &auth_frame)
        .await
        .unwrap();

    // Read AuthResponse, Snapshot, and SubscriptionState.
    let af = read_next_frame(&mut cli).await;
    assert_eq!(af.msg_type, MSG_AUTH_RESPONSE.raw());
    let auth_resp: noxa_netproto::AuthResponse = decode(Some(&af)).unwrap();
    assert!(auth_resp.ok, "auth failed: {}", auth_resp.reason);
    let _snap = read_next_frame(&mut cli).await;
    let _subs = read_next_frame(&mut cli).await;

    let cid = auth_resp.client_id.clone();
    let client = server.client_by_id(&cid).expect("client registered");
    if channel_id > 0 {
        state.move_client(&cid, channel_id).unwrap();
    }
    (client, cli, auth_resp, handle)
}

#[tokio::test]
async fn finding1_role_broadcast_filter_delivers_and_gates_media_events() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Alpha"));
    state.add_channel(make_channel(2, "Beta"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let call_store = MemCallStore::new();
    let push = MockPushHook::new();
    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        Some(call_store.clone()),
        Some(push.clone()),
        MediaE2eeConfig::default(),
    );

    let auth = MapAuthBackend::new(vec![
        (1, "u-alice", "Alice", "pw"),
        (2, "u-bob", "Bob", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (bob, mut bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 2).await;
    // Drain any join snapshots queued by login before testing role broadcast filtering.
    while tokio::time::timeout(
        Duration::from_millis(40),
        read_frame_limit_async(&mut alice_cli, 1024 * 1024),
    )
    .await
    .is_ok()
    {}
    while tokio::time::timeout(
        Duration::from_millis(40),
        read_frame_limit_async(&mut bob_cli, 1024 * 1024),
    )
    .await
    .is_ok()
    {}

    let alice_id = alice.id();
    let bob_id = bob.id();

    // 1. whisper: delivered when speaking & allowed, dropped when not speaking.
    state.set_speaking(&alice_id, true);
    let whisper_payload = noxa_server::event_envelope(
        EVENT_WHISPER,
        &serde_json::json!({
            "channel_id": 1,
            "from_client_id": alice_id,
            "from_unique_id": "u-alice",
            "from_nickname": "Alice",
            "speaking": true,
        }),
    )
    .unwrap();
    bc.broadcast_to_client(&bob_id, &whisper_payload).unwrap();
    let wf = read_next_frame(&mut bob_cli).await;
    assert_eq!(wf.msg_type, MSG_EVENT.raw());
    assert!(String::from_utf8_lossy(&wf.payload).contains("\"whisper\""));

    state.set_speaking(&alice_id, false);
    bc.broadcast_to_client(&bob_id, &whisper_payload).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            read_frame_limit_async(&mut bob_cli, 65536),
        )
        .await
        .is_err(),
        "whisper with speaking=true when source is not speaking must be dropped"
    );

    // 2. stream_watch_started & stream_upload_changed:
    voice
        .st
        .lock()
        .unwrap()
        .publications
        .push(VideoPublication {
            publisher_id: alice_id.clone(),
            slot: SLOT_SCREEN.to_string(),
            generation: 7,
            quality_mode: "source".to_string(),
            ..Default::default()
        });
    let watch_hint = noxa_server::event_envelope(
        EVENT_STREAM_WATCH_STARTED,
        &serde_json::json!({
            "publisher_id": alice_id,
            "slot": "screen",
            "generation": "7",
        }),
    )
    .unwrap();
    let upload_hint = noxa_server::event_envelope(
        EVENT_STREAM_UPLOAD_CHANGED,
        &serde_json::json!({
            "publisher_id": alice_id,
            "slot": "screen",
            "generation": "7",
        }),
    )
    .unwrap();
    bc.broadcast_to_client(&alice_id, &watch_hint).unwrap();
    let f1 = read_next_frame(&mut alice_cli).await;
    assert!(String::from_utf8_lossy(&f1.payload).contains(EVENT_STREAM_WATCH_STARTED));

    bc.broadcast_to_client(&alice_id, &upload_hint).unwrap();
    let f2 = read_next_frame(&mut alice_cli).await;
    assert!(String::from_utf8_lossy(&f2.payload).contains(EVENT_STREAM_UPLOAD_CHANGED));

    // Dropped for non-publisher bob.
    bc.broadcast_to_client(&bob_id, &watch_hint).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            read_frame_limit_async(&mut bob_cli, 65536),
        )
        .await
        .is_err()
    );

    // Non-source publication drops stream_upload_changed.
    voice.st.lock().unwrap().publications[0].quality_mode = "simulcast".to_string();
    bc.broadcast_to_client(&alice_id, &upload_hint).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            read_frame_limit_async(&mut alice_cli, 65536),
        )
        .await
        .is_err(),
        "stream_upload_changed must be dropped for non-source publication"
    );

    // 3. private_call_signal delivered ONLY when call is live, both accepted, sender online/unrevoked.
    let start_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "u-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &start_req)
        .await
        .unwrap();
    let mut call_id = String::new();
    for _ in 0..4 {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            let res: CallResult = decode(Some(&f)).unwrap();
            call_id = res.call.unwrap().id;
            break;
        }
    }
    assert!(!call_id.is_empty());

    let accept_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "accept".to_string(),
            id: call_id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_cli, &accept_req)
        .await
        .unwrap();
    for _ in 0..4 {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break;
        }
    }

    // Send real call signal from Alice to Bob through the role broadcast writer!
    let sig_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "signal".to_string(),
            id: call_id.clone(),
            target: "u-bob".to_string(),
            signal: STANDARD.encode([0x42u8; 48]),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &sig_req)
        .await
        .unwrap();
    let mut saw_sig = false;
    for _ in 0..4 {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == MSG_EVENT.raw()
            && String::from_utf8_lossy(&f.payload).contains(EVENT_PRIVATE_CALL_SIGNAL)
        {
            saw_sig = true;
            break;
        }
    }
    assert!(
        saw_sig,
        "private_call_signal must pass role-mode broadcast writer"
    );

    // Revoking sender causes role filter to drop queued private_call_signal.
    alice.revoke_session();
    let raw_sig = noxa_server::event_envelope(
        EVENT_PRIVATE_CALL_SIGNAL,
        &serde_json::json!({
            "call_id": call_id,
            "from": "u-alice",
            "to": "u-bob",
            "body": STANDARD.encode([0x55u8; 48]),
        }),
    )
    .unwrap();
    bc.broadcast_to_client(&bob_id, &raw_sig).unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(80),
            read_frame_limit_async(&mut bob_cli, 65536),
        )
        .await
        .is_err(),
        "private_call_signal from revoked sender must be dropped"
    );

    drop(alice_cli);
    drop(bob_cli);
    let _ = h_a.await;
    let _ = h_b.await;
}

#[tokio::test]
async fn finding2_and_17_and_22_media_limits_wire_and_broadcast_interception() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let settings = MemSettings::new();
    let committer = MockLimitsCommitter::new();
    let ext = MediaExtension::builder().build_with(
        None,
        None,
        None,
        Some(committer),
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let auth = MapAuthBackend::new(vec![(1, "u-alice", "Alice", "pw")]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            settings: Some(settings),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    // 1. Real auth handshake stamps media_limits via auth_handlers.rs -> ExtensionDispatcher::write_auth_response!
    let (client, mut cli, auth_resp, handle) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    assert!(
        auth_resp.media_limits.is_some(),
        "AuthResponse must be stamped with media_limits by MediaExtension"
    );
    let cid = client.id();

    // Drain join event before publishing new media limits.
    while tokio::time::timeout(
        Duration::from_millis(40),
        read_frame_limit_async(&mut cli, 1024 * 1024),
    )
    .await
    .is_ok()
    {}

    // 2. publish_locked queues MEDIA_LIMITS_NOTIFICATION -> broadcast writer intercepts and writes MsgMediaLimitsChanged!
    let new_limits = MediaLimits {
        video_max_bitrate: 2_500_000,
        video_max_width: 1920,
        video_max_height: 1080,
    };
    ext.media_limits()
        .publish_locked(&server, new_limits)
        .unwrap();

    let changed_frame = read_next_frame(&mut cli).await;
    assert_eq!(changed_frame.msg_type, MSG_MEDIA_LIMITS_CHANGED.raw());
    let changed: MediaLimitsChanged = decode(Some(&changed_frame)).unwrap();
    assert_eq!(changed.revision, 1);
    assert_eq!(changed.limits, new_limits);
    assert_eq!(ext.media_limits().pending_revision(&cid), 0);
    assert!(!client.is_closed());

    // 3. Finding 17: mark_ready(false) removes instead of leaking entry.
    ext.media_limits().mark_ready("never-existed", false);
    assert_eq!(ext.media_limits().pending_revision("never-existed"), 0);
    ext.media_limits().mark_ready(&cid, false);
    assert!(
        !ext.media_limits()
            .begin_delivery(&client, 2, Duration::from_secs(5))
    );

    // 4. Finding 22: i32::try_from overflow rejected cleanly as Invalid.
    let overflow = MediaLimits {
        video_max_bitrate: 1_000_000,
        video_max_width: i64::from(i32::MAX) + 1,
        video_max_height: 720,
    };
    assert!(matches!(
        ext.media_limits()
            .save_media_limits(&server, None, "u-alice", overflow)
            .await,
        Err(noxa_server::MediaLimitsError::Invalid)
    ));

    drop(cli);
    let _ = handle.await;
}

#[tokio::test]
async fn finding3_tcp_server_on_disconnect_invokes_media_extension() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let call_store = MemCallStore::new();
    let push = MockPushHook::new();
    let e2ee = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        Some(call_store.clone()),
        Some(push.clone()),
        e2ee,
    );
    let auth = MapAuthBackend::new(vec![
        (1, "u-alice", "Alice", "pw"),
        (2, "u-bob", "Bob", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (_bob, _bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 1).await;
    let alice_id = alice.id();

    let _undo = ext
        .seats()
        .take_media_seat(ext.e2ee(), &server, Some(voice.as_ref()), &alice, 1)
        .unwrap();
    assert_eq!(ext.seats().seat(&alice_id), 1);

    let start_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "u-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &start_req)
        .await
        .unwrap();
    let mut call_id = String::new();
    for _ in 0..4 {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            let res: CallResult = decode(Some(&f)).unwrap();
            call_id = res.call.unwrap().id;
            break;
        }
    }
    assert!(!call_id.is_empty());

    // Closing Alice's stream triggers TcpServer::on_disconnect -> MediaExtension::on_disconnect!
    drop(alice_cli);
    let _ = h_a.await;

    assert_eq!(ext.seats().seat(&alice_id), 0, "seat must be released");
    assert!(
        voice.st.lock().unwrap().closed_peers.contains(&alice_id),
        "MediaExtension voice peer must be closed on disconnect"
    );
    let ended = ext.private_calls().live_call(&call_id).await.unwrap();
    assert_ne!(ended.ended_at, 0, "private call must end on disconnect");

    drop(_bob_cli);
    let _ = h_b.await;
}

#[test]
fn finding6_canonical_dm_key_strict_validation() {
    let signing = ed25519_dalek::SigningKey::from_bytes(&[0x33u8; 32]);
    let mut priv64 = [0u8; 64];
    priv64[..32].copy_from_slice(&signing.to_bytes());
    priv64[32..].copy_from_slice(signing.verifying_key().as_bytes());
    let enc_kp = noxa_e2ee::generate_x25519().unwrap();
    let enc32: [u8; 32] = enc_kp.public.as_slice().try_into().unwrap();

    // 1. Valid record with HTML chars (<, >, &) in UID (Go json.Marshal escapes them).
    let rec = noxa_e2ee::sign_key_record("u<alice>&1", &enc32, &priv64).unwrap();
    assert_eq!(canonical_dm_key(&rec), Some(rec.clone()));

    // 2. Reject record with extra unknown field in JSON body.
    let body = rec.strip_prefix("noxa-dm-key-v1:").unwrap();
    let mut json_val: serde_json::Value =
        serde_json::from_slice(&STANDARD.decode(body).unwrap()).unwrap();
    json_val
        .as_object_mut()
        .unwrap()
        .insert("extra".to_string(), serde_json::json!(1));
    let tampered = format!(
        "noxa-dm-key-v1:{}",
        STANDARD.encode(serde_json::to_vec(&json_val).unwrap())
    );
    assert!(
        canonical_dm_key(&tampered).is_none(),
        "key record with extra JSON field must be rejected"
    );

    // 3. Reject key record with all-zero low-order X25519 key.
    let zero_key = [0u8; 32];
    assert!(noxa_e2ee::sign_key_record("u-zero", &zero_key, &priv64).is_err());
    let sig_payload = format!(
        "noxa/dm-identity/v1\0{{\"UID\":\"u-zero\",\"SigningKey\":\"{}\",\"EncryptionKey\":\"{}\"}}",
        STANDARD.encode(&priv64[32..]),
        STANDARD.encode(zero_key),
    );
    use ed25519_dalek::Signer as _;
    let sig = signing.sign(sig_payload.as_bytes());
    let body_json = format!(
        "{{\"uid\":\"u-zero\",\"signing_key\":\"{}\",\"encryption_key\":\"{}\",\"signature\":\"{}\"}}",
        STANDARD.encode(&priv64[32..]),
        STANDARD.encode(zero_key),
        STANDARD.encode(sig.to_bytes()),
    );
    let low_order_rec = format!("noxa-dm-key-v1:{}", STANDARD.encode(body_json.as_bytes()));
    assert!(
        canonical_dm_key(&low_order_rec).is_none(),
        "key record with all-zero X25519 encryption key must be rejected"
    );
}

#[test]
fn finding7_stream_timing_query_prevents_double_decoding_and_param_injection() {
    let token = "ab".repeat(32);
    let q_double = format!(
        "publisher_id=pub%2520id&slot=screen&generation=1&ssrc=100&route_token={token}&peer_id=p1&ingress_started_at=12345"
    );
    let parsed =
        stream_timing_query(&q_double).expect("single percent-decoding should preserve %20");
    assert_eq!(parsed.route.publisher_id, "pub%20id");

    let q_inject = format!(
        "publisher_id=pub%26slot%3Dcam&slot=screen&generation=1&ssrc=100&route_token={token}&peer_id=p1&ingress_started_at=12345"
    );
    let parsed2 =
        stream_timing_query(&q_inject).expect("encoded &/= in value must stay inside publisher_id");
    assert_eq!(parsed2.route.publisher_id, "pub&slot=cam");
    assert_eq!(parsed2.route.slot, "screen");
}

#[tokio::test]
async fn finding9_and_10_group_call_offline_push_and_custom_ring_expiry() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let call_store = MemCallStore::new();
    call_store.groups.lock().unwrap().insert(
        "grp-1".to_string(),
        Conversation {
            id: "grp-1".to_string(),
            members: vec![
                ConversationMember {
                    unique_id: "u-alice".to_string(),
                    pending: false,
                    ..Default::default()
                },
                ConversationMember {
                    unique_id: "u-offline".to_string(),
                    pending: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let push = MockPushHook::new();
    push.reachable
        .lock()
        .unwrap()
        .insert("u-offline".to_string(), true);

    let mut builder = MediaExtension::builder();
    builder.private_call_store = Some(call_store.clone());
    builder.push_hook = Some(push.clone());
    builder.private_calls = Some(PrivateCallsManager::with_timeouts(
        Duration::from_secs(1),
        Duration::from_secs(60),
    ));
    let ext = builder.build();

    let auth = MapAuthBackend::new(vec![
        (1, "u-alice", "Alice", "pw"),
        (2, "u-offline", "Offline", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc),
            authority: Some(authority),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (_alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;

    let grp_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            conversation_id: "grp-1".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &grp_req)
        .await
        .unwrap();
    let mut started_call = None;
    for _ in 0..4 {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            let res: CallResult = decode(Some(&f)).unwrap();
            started_call = res.call;
            break;
        }
    }
    let call = started_call.expect("group call with offline push member should start");
    assert_eq!(
        call.ring_until - call.created_at,
        1,
        "ring_until must derive from ring_timeout"
    );
    assert_eq!(call.participants.len(), 2);
    assert_eq!(call.participants[1].unique_id, "u-offline");
    assert_eq!(call.participants[1].state, "ringing");

    // Finding 10: ring_timeout = 1s actually expires the call to missed/ended!
    tokio::time::sleep(Duration::from_millis(1350)).await;
    let expired = ext.private_calls().live_call(&call.id).await.unwrap();
    assert_ne!(
        expired.ended_at, 0,
        "custom 1s ring_timeout must expire the call"
    );
    assert_eq!(expired.participants[1].state, "missed");

    drop(alice_cli);
    let _ = h_a.await;
}

#[tokio::test]
async fn finding11_13_14_16_20_capabilities_diagnostics_and_seats() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();

    // Finding 11: HEVC advertised when e2ee NOT required; omitted when voice is None.
    let ext_no_e2ee = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let ext_no_voice = MediaExtension::builder().build_with(
        None,
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            ..Default::default()
        },
    );
    assert!(
        ext_no_e2ee
            .capabilities(&server)
            .contains(&CAPABILITY_STREAM_HEVC)
    );
    assert!(
        !ext_no_voice
            .capabilities(&server)
            .contains(&CAPABILITY_STREAM_VIDEO_QUALITY)
    );

    // Finding 13: log_stream_status with Duration::ZERO returns immediately without panic.
    let (_tx, rx) = tokio::sync::watch::channel(false);
    noxa_server::log_stream_status(Arc::clone(&server), voice.clone(), Duration::ZERO, rx).await;

    // Finding 14: direct-loopback enforcement, Cache-Control: no-store, and control-char filter rejection.
    let remote_ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 10));
    let mut proxy_hdrs = HashMap::new();
    proxy_hdrs.insert("X-Forwarded-For".to_string(), "198.51.100.1".to_string());
    let empty_hdrs = HashMap::new();

    let v_remote = handle_voice_diagnostics_http(
        &server,
        ext_no_e2ee.voice_state(),
        Some(voice.as_ref()),
        remote_ip,
        "GET",
        "",
        "",
        &empty_hdrs,
    );
    assert_eq!(v_remote.status, 403);
    assert_eq!(v_remote.cache_control, "no-store");

    let v_ctrl = handle_voice_diagnostics_http(
        &server,
        ext_no_e2ee.voice_state(),
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "GET",
        "bad\nid",
        "",
        &empty_hdrs,
    );
    assert_eq!(v_ctrl.status, 400);

    let op_proxy = handle_stream_operator_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "GET",
        "",
        &proxy_hdrs,
    );
    assert_eq!(op_proxy.status, 403);
    assert_eq!(op_proxy.cache_control, "no-store");

    let route_remote = handle_stream_route_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        remote_ip,
        "GET",
        "",
        &empty_hdrs,
    );
    assert_eq!(route_remote.status, 403);
    assert_eq!(route_remote.cache_control, "no-store");

    // Finding 16 & 20: end_replaced_voice closes peer on MediaVoiceBackend,
    // and carry_media_seat with channel <= 0 parks the seat.
    let e2ee_req = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let seats = MediaSeats::new();
    let _ = seats.take(
        1,
        "dead-c",
        MediaSeatId {
            principal: "u-dup".to_string(),
            device: "dev-1".to_string(),
        },
        MEDIA_E2EE_MAX_VOICE,
        None,
    );
    let (live_c, _rd, _rx) = make_client(&state, &bc, "live-c", "u-dup", "Dup", 5, 1);
    live_c.set_device_id("dev-1");
    let _undo = seats
        .take_media_seat(&e2ee_req, &server, Some(voice.as_ref()), &live_c, 1)
        .unwrap();
    assert!(
        voice
            .st
            .lock()
            .unwrap()
            .closed_peers
            .contains(&"dead-c".to_string()),
        "replaced dead peer must be closed on MediaVoiceBackend"
    );
    assert_eq!(seats.seat("live-c"), 1);

    // Moving to channel 0 must park, not consume a seat in channel 0.
    seats
        .carry_media_seat(&e2ee_req, &server, Some(voice.as_ref()), "live-c", 0)
        .unwrap();
    assert_eq!(seats.seat("live-c"), 0);
}

#[tokio::test]
async fn finding4_5_12_21_toctou_revocation_lifecycle_and_live_publisher_guard() {
    struct VanishingChannelLifecycle {
        calls: Mutex<usize>,
    }

    #[async_trait]
    impl ChannelLifecycleBackend for VanishingChannelLifecycle {
        async fn channel_exists(&self, _channel_id: i64) -> bool {
            let mut n = self.calls.lock().unwrap();
            *n += 1;
            // Exists before recorder.start, gone immediately after!
            *n == 1
        }
    }

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Alpha"));
    state.add_channel(make_channel(2, "Beta"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let recorder = MockRecorder::new();
    let lifecycle: Arc<dyn ChannelLifecycleBackend> = Arc::new(VanishingChannelLifecycle {
        calls: Mutex::new(0),
    });
    let call_store = MemCallStore::new();
    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        Some(recorder.clone()),
        Some(lifecycle),
        None,
        Some(call_store),
        None,
        MediaE2eeConfig::default(),
    );
    let auth = MapAuthBackend::new(vec![
        (1, "u-alice", "Alice", "pw"),
        (2, "u-bob", "Bob", "pw"),
    ]);
    // Policy where Bob can CONNECT in channel 1 but NOT channel 2 (and no WHISPER).
    let policy = RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_string(),
            permissions: vec![Capability::VIEW_CHANNEL, Capability::CONNECT],
            ..Default::default()
        }],
        members: vec![RoleMember {
            user_id: 2,
            role_ids: vec![],
        }],
        channels: vec![
            ChannelPolicy {
                channel_id: 1,
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 2,
                overrides: vec![RoleOverride {
                    role_id: 1,
                    capability: Capability::CONNECT,
                    effect: OverrideEffect::DENY,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let eval = RoleEvaluator::new(policy.clone()).unwrap();
    let authority = Arc::new(StaticRoleAuthority::new(policy));
    let turn = TurnManager::new("noxa.test", 32, 1_000_000);
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            relay: Some(turn),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (bob, mut bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 1).await;
    while tokio::time::timeout(
        Duration::from_millis(40),
        read_frame_limit_async(&mut alice_cli, 1024 * 1024),
    )
    .await
    .is_ok()
    {}
    while tokio::time::timeout(
        Duration::from_millis(40),
        read_frame_limit_async(&mut bob_cli, 1024 * 1024),
    )
    .await
    .is_ok()
    {}

    // Finding 12: refresh_role_publishers uses LIVE subscriber_channel_id!
    noxa_server::refresh_role_publishers(
        &server,
        voice.as_ref(),
        &ext.voice_state().publisher_guard_mu,
        &eval,
    );
    let guard = voice.st.lock().unwrap().publisher_guard.clone().unwrap();
    assert!(guard(noxa_webrtc::PublisherAccess {
        subscriber_id: bob.id(),
        publisher_id: alice.id(),
        channel_id: 1,
        subscriber_channel_id: 1,
    }));
    // Without re-calling refresh_role_publishers, moving subscriber to channel 2
    // passes subscriber_channel_id=2 and is immediately denied!
    assert!(
        !guard(noxa_webrtc::PublisherAccess {
            subscriber_id: bob.id(),
            publisher_id: alice.id(),
            channel_id: 1,
            subscriber_channel_id: 2,
        }),
        "guard must evaluate live subscriber_channel_id instead of stale snapshot"
    );

    // Finding 5: Recording start where channel vanishes during start MUST stop the recorder and return NOT_FOUND!
    let rec_start = encode(
        MSG_RECORDING_CONTROL,
        &RecordingControl {
            channel_id: 1,
            action: "start".to_string(),
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &rec_start)
        .await
        .unwrap();
    let rec_err: WireError = decode(Some(&read_next_frame(&mut alice_cli).await)).unwrap();
    assert_eq!(rec_err.code, noxa_server::ERR_CODE_NOT_FOUND);
    assert!(
        recorder.stopped.lock().unwrap().contains(&1),
        "recorder must be stopped if channel vanishes during start"
    );

    // Finding 4: change_private_call on missing call returns permission denied without deadlocking state lock.
    let missing_call = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "get".to_string(),
            id: new_uuid_v4().unwrap(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &missing_call)
        .await
        .unwrap();
    let call_err: WireError = decode(Some(&read_next_frame(&mut alice_cli).await)).unwrap();
    assert_eq!(call_err.code, ERR_CODE_PERMISSION_DENIED);

    // Finding 5: Revoked session rejected cleanly by revoke_relay and handle_audio_state_set.
    bob.revoke_session();
    let rev_req = encode(
        MSG_RELAY_REQUEST,
        &RelayRequest {
            action: "revoke".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    // The dispatch gate rejects revoked sessions before any handler runs...
    server.dispatch(&bob, &rev_req).await.unwrap();
    let gate_err: WireError = decode(Some(&read_next_frame(&mut bob_cli).await)).unwrap();
    assert_eq!(gate_err.code, noxa_server::ERR_CODE_NOT_AUTHENTICATED);
    // ...and the handler itself re-checks revocation under role_metadata_mu
    // (covers revocation racing past the gate).
    noxa_server::handle_relay(
        &server,
        ext.relay_state(),
        &bob,
        MSG_RELAY_REQUEST,
        &rev_req,
    )
    .await
    .unwrap();
    let rev_err: WireError = decode(Some(&read_next_frame(&mut bob_cli).await)).unwrap();
    assert_eq!(rev_err.code, ERR_CODE_PERMISSION_DENIED);

    let audio_req = encode(
        MSG_AUDIO_STATE_SET,
        &AudioStateSet {
            muted: true,
            deafened: false,
        },
    )
    .unwrap();
    noxa_server::handle_audio_state_set(&server, &bob, MSG_AUDIO_STATE_SET, &audio_req)
        .await
        .unwrap();
    let audio_err: WireError = decode(Some(&read_next_frame(&mut bob_cli).await)).unwrap();
    assert_eq!(audio_err.code, ERR_CODE_PERMISSION_DENIED);

    drop(alice_cli);
    drop(bob_cli);
    let _ = h_a.await;
    let _ = h_b.await;
}

// --- Local CodeRabbit CLI Review Regression Tests (Findings 1–6) ---

#[tokio::test]
async fn cr_finding1_channel_move_carries_rejects_full_64_seat_rolls_back_and_parks_on_leave() {
    use noxa_netproto::{
        JoinChannel, KickClient, MSG_JOIN_CHANNEL, MSG_KICK_CLIENT, MSG_MOVE_CLIENT, MoveClient,
    };
    use noxa_server::{ChatContentExtension, CompositeExtensionDispatcher};

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Alpha"));
    state.add_channel(make_channel(2, "Beta"));
    state.add_channel(make_channel(3, "Full64"));
    let mut cap1 = make_channel(4, "Cap1");
    cap1.max_clients = 1;
    state.add_channel(cap1);

    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let e2ee = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let media_ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        e2ee,
    );
    let chat_ext = Arc::new(ChatContentExtension::new());
    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        chat_ext.clone(),
        media_ext.clone(),
    ]));

    let mut policy = full_role_policy(3, 3, 1);
    policy.channels.push(ChannelPolicy {
        channel_id: 3,
        ..Default::default()
    });
    policy.channels.push(ChannelPolicy {
        channel_id: 4,
        ..Default::default()
    });
    policy.roles[0].permissions.push(Capability::MOVE_MEMBERS);
    policy.roles[0].permissions.push(Capability::KICK_MEMBERS);
    let auth = MapAuthBackend::new(vec![
        (1, "u-alice", "Alice", "pw"),
        (2, "u-bob", "Bob", "pw"),
        (3, "u-mod", "Mod", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(policy));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(composite),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (bob, mut bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 4).await;
    let (_modc, mut mod_cli, _, h_m) = login_external_client(&server, &state, "Mod", "pw", 1).await;
    let alice_id = alice.id();

    for cli in [&mut alice_cli, &mut bob_cli, &mut mod_cli] {
        while tokio::time::timeout(
            Duration::from_millis(30),
            read_frame_limit_async(cli, 1024 * 1024),
        )
        .await
        .is_ok()
        {}
    }

    // Seat Alice in channel 1.
    let _undo = media_ext
        .seats()
        .take_media_seat(media_ext.e2ee(), &server, Some(voice.as_ref()), &alice, 1)
        .expect("alice takes seat in ch 1");
    assert_eq!(media_ext.seats().seat(&alice_id), 1);

    // 1. Move Alice to channel 2 -> seat carries cleanly to channel 2.
    let join_ch2 = encode(
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            channel_id: 2,
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &join_ch2)
        .await
        .unwrap();
    let mut joined_ch2 = false;
    for _ in 0..8 {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CHANNEL_JOINED.raw() {
            joined_ch2 = true;
            break;
        }
    }
    assert!(joined_ch2, "Alice must join channel 2");
    assert_eq!(media_ext.seats().seat(&alice_id), 2);
    assert_eq!(state.get_client(&alice_id).unwrap().channel_id, 2);

    // 2. Fill channel 3 to the 64-seat encrypted-voice cap with distinct seated sessions.
    for i in 0..MEDIA_E2EE_MAX_VOICE {
        let cid = format!("seat-filler-{i}");
        assert!(
            media_ext
                .seats()
                .take(
                    3,
                    &cid,
                    MediaSeatId {
                        principal: format!("u-filler-{i}"),
                        device: format!("dev-filler-{i}"),
                    },
                    MEDIA_E2EE_MAX_VOICE,
                    None,
                )
                .is_some(),
            "filler {i} must seat in ch 3"
        );
    }
    assert_eq!(media_ext.seats().others(3, &alice_id), MEDIA_E2EE_MAX_VOICE);

    // Self-join to full channel 3 must fail with MEDIA_E2EE_REASON_CHANNEL_FULL without touching ch 2 or ch 3 seats.
    let join_ch3 = encode(
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            channel_id: 3,
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &join_ch3)
        .await
        .unwrap();
    let err3 = loop {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == MSG_ERROR.raw() {
            break decode::<WireError>(Some(&f)).unwrap();
        }
    };
    assert_eq!(err3.code, ERR_CODE_PERMISSION_DENIED);
    assert!(
        err3.message.contains(MEDIA_E2EE_REASON_CHANNEL_FULL),
        "expected channel_full reason, got: {}",
        err3.message
    );
    assert_eq!(
        media_ext.seats().seat(&alice_id),
        2,
        "Alice's seat must remain in ch 2"
    );
    assert_eq!(media_ext.seats().others(3, &alice_id), MEDIA_E2EE_MAX_VOICE);
    assert_eq!(state.get_client(&alice_id).unwrap().channel_id, 2);

    // Moderator move of Alice into full channel 3 must also fail cleanly with MEDIA_E2EE_REASON_CHANNEL_FULL.
    let mod_move_ch3 = encode(
        MSG_MOVE_CLIENT,
        &MoveClient {
            client_id: alice_id.clone(),
            channel_id: 3,
            ack_requested: true,
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut mod_cli, &mod_move_ch3)
        .await
        .unwrap();
    let mod_err3 = loop {
        let f = read_next_frame(&mut mod_cli).await;
        if f.msg_type == MSG_ERROR.raw() {
            break decode::<WireError>(Some(&f)).unwrap();
        }
    };
    assert_eq!(mod_err3.code, ERR_CODE_PERMISSION_DENIED);
    assert!(mod_err3.message.contains(MEDIA_E2EE_REASON_CHANNEL_FULL));
    assert_eq!(media_ext.seats().seat(&alice_id), 2);
    assert_eq!(media_ext.seats().others(3, &alice_id), MEDIA_E2EE_MAX_VOICE);

    // 3. Moving Alice into channel 4 (max_clients=1, occupied by Bob) must roll back via SeatUndo.
    let join_ch4 = encode(
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            channel_id: 4,
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &join_ch4)
        .await
        .unwrap();
    let err4 = loop {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == MSG_ERROR.raw() {
            break decode::<WireError>(Some(&f)).unwrap();
        }
    };
    assert_eq!(err4.code, ERR_CODE_CONFLICT);
    assert_eq!(
        media_ext.seats().seat(&alice_id),
        2,
        "failed move must roll back Alice's seat to channel 2"
    );
    assert_eq!(
        media_ext.seats().others(4, ""),
        0,
        "channel 4 must have no leaked seat"
    );

    // 4. Leaving to lobby (channel_id = 0) parks Alice's seat (counted in neither ch 2 nor any channel).
    let leave_lobby = encode(
        MSG_JOIN_CHANNEL,
        &JoinChannel {
            channel_id: 0,
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &leave_lobby)
        .await
        .unwrap();
    let mut left_lobby = false;
    for _ in 0..8 {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CHANNEL_JOINED.raw() {
            left_lobby = true;
            break;
        }
    }
    assert!(left_lobby);
    assert_eq!(
        media_ext.seats().seat(&alice_id),
        0,
        "lobby leave must park seat"
    );
    assert_eq!(
        media_ext.seats().others(2, ""),
        0,
        "channel 2 seat count must drop to 0"
    );

    // 5. Kicking Bob releases Bob's seat immediately inside remove_role_session_locked.
    let _bob_undo = media_ext
        .seats()
        .take_media_seat(media_ext.e2ee(), &server, Some(voice.as_ref()), &bob, 4)
        .expect("bob takes seat in ch 4");
    assert_eq!(media_ext.seats().seat(&bob.id()), 4);
    let kick_bob = encode(
        MSG_KICK_CLIENT,
        &KickClient {
            client_id: bob.id(),
            from_server: true,
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut mod_cli, &kick_bob)
        .await
        .unwrap();
    let mut kicked = false;
    for _ in 0..8 {
        let f = read_next_frame(&mut mod_cli).await;
        if f.msg_type == noxa_netproto::MSG_CLIENT_REMOVED.raw() {
            kicked = true;
            break;
        }
    }
    assert!(kicked);
    assert_eq!(
        media_ext.seats().seat(&bob.id()),
        0,
        "kick must release media seat immediately"
    );

    drop(alice_cli);
    drop(bob_cli);
    drop(mod_cli);
    let _ = h_a.await;
    let _ = h_b.await;
    let _ = h_m.await;
}

#[tokio::test]
async fn cr_finding2_on_disconnect_ext_completes_before_resume_reuses_client_id() {
    use tokio::sync::Notify;

    struct BarrierExt {
        inner: Arc<MediaExtension>,
        entered: Arc<Notify>,
        release: Arc<Notify>,
        finished: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait]
    impl ExtensionDispatcher for BarrierExt {
        async fn dispatch(
            &self,
            server: &TcpServer,
            client: &Arc<Client>,
            msg_type: noxa_netproto::MessageType,
            frame: &Frame,
        ) -> Result<bool, DispatchError> {
            self.inner.dispatch(server, client, msg_type, frame).await
        }

        async fn on_disconnect(&self, server: &Arc<TcpServer>, client: &Arc<Client>) {
            self.entered.notify_one();
            self.release.notified().await;
            self.inner.on_disconnect(server, client).await;
            self.finished
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Main"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let media_ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let entered = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let barrier_ext = Arc::new(BarrierExt {
        inner: media_ext.clone(),
        entered: entered.clone(),
        release: release.clone(),
        finished: finished.clone(),
    });
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc),
            extension_dispatcher: Some(barrier_ext),
            ..Default::default()
        },
    );

    let (old_srv, _old_cli) = duplex(1024);
    let old_client = Client::new(
        "c-resume-1".to_string(),
        "127.0.0.1:42001".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(old_srv)),
    );
    old_client.set_identity("u-alice", "Alice", 1, false);
    old_client.mark_goodbye(true); // updating departure -> eligible for parking
    state.add_client(StateClient {
        client_id: "c-resume-1".to_string(),
        user_id: 1,
        unique_id: "u-alice".to_string(),
        nickname: "Alice".to_string(),
        channel_id: 1,
        ..Default::default()
    });
    let binding = noxa_server::resume_binding("u-alice", &old_client.session_key());
    let token = server
        .resume_store()
        .issue(&old_client, "u-alice", &binding);

    // Start disconnect cleanup in background; it pauses inside `ext.on_disconnect`.
    let srv_disc = Arc::clone(&server);
    let old_disc = Arc::clone(&old_client);
    let disc_task = tokio::spawn(async move {
        srv_disc.on_disconnect(&old_disc).await;
        old_disc.mark_gone();
    });

    entered.notified().await;

    // While `ext.on_disconnect` is still paused, the parked entry MUST NOT be
    // published yet (even if probed directly), and `claim_resume` must wait
    // until `ext.on_disconnect` completes!
    assert!(
        server.resume_store().take_parked("c-resume-1").is_none(),
        "parked session must not become claimable before ext.on_disconnect finishes"
    );

    let (new_srv, _new_cli) = duplex(1024);
    let new_client = Client::new(
        "c-temp".to_string(),
        "127.0.0.1:42002".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(new_srv)),
    );
    new_client.set_resume_offer(token, true);

    let srv_resume = Arc::clone(&server);
    let new_c = Arc::clone(&new_client);
    let resume_task = tokio::spawn(async move { srv_resume.claim_resume(&new_c, "u-alice").await });

    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(
        !resume_task.is_finished(),
        "claim_resume must wait for ext.on_disconnect to finish"
    );
    assert!(!finished.load(std::sync::atomic::Ordering::SeqCst));

    // Unblock ext.on_disconnect; now both disconnect and resume complete in order.
    release.notify_one();
    disc_task.await.unwrap();
    let resumed = resume_task
        .await
        .unwrap()
        .expect("claim_resume should succeed after ext.on_disconnect completes");
    assert!(
        finished.load(std::sync::atomic::Ordering::SeqCst),
        "ext.on_disconnect must have finished strictly before claim_resume returned"
    );
    assert_eq!(resumed.client_id, "c-resume-1");
    assert_eq!(voice.st.lock().unwrap().closed_peers.len(), 1);

    // Repeat on_disconnect on stale old_client MUST NOT run ext.on_disconnect again
    // or close the newly resumed session's WebRTC peer.
    server.on_disconnect(&old_client).await;
    assert_eq!(
        voice.st.lock().unwrap().closed_peers.len(),
        1,
        "stale repeat on_disconnect must not close resumed client's WebRTC peer"
    );
}

#[tokio::test]
async fn cr_finding3_role_channel_lease_and_voice_signal_do_not_hold_metadata_lock_on_socket_write()
{
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Main"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc),
            authority: Some(authority),
            ..Default::default()
        },
    );

    // Tiny 8-byte duplex buffer with nobody reading the client end -> writes block immediately.
    let (stalled_srv, _stalled_cli_unread) = duplex(8);
    let client = Client::new(
        "c-stalled".to_string(),
        "127.0.0.1:43001".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(stalled_srv)),
    );
    client.set_identity("u-alice", "Alice", 1, false);
    state.add_client(StateClient {
        client_id: "c-stalled".to_string(),
        user_id: 1,
        unique_id: "u-alice".to_string(),
        nickname: "Alice".to_string(),
        channel_id: 1,
        ..Default::default()
    });

    // Second healthy client whose `handle_audio_state_set` acquires `role_metadata_mu`.
    let (probe_srv, mut probe_cli) = duplex(4096);
    let probe = Client::new(
        "c-probe".to_string(),
        "127.0.0.1:43002".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(probe_srv)),
    );
    probe.set_identity("u-bob", "Bob", 2, false);
    state.add_client(StateClient {
        client_id: "c-probe".to_string(),
        user_id: 2,
        unique_id: "u-bob".to_string(),
        nickname: "Bob".to_string(),
        channel_id: 1,
        ..Default::default()
    });
    let probe_frame = encode(
        MSG_AUDIO_STATE_SET,
        &AudioStateSet {
            muted: true,
            deafened: false,
        },
    )
    .unwrap();

    // 1. handle_priority_speaker with ack_requested=true blocks on socket write,
    //    NOT while holding role_metadata_mu.
    let ps_frame = encode(
        MSG_PRIORITY_SPEAKER,
        &PrioritySpeaker {
            active: true,
            ack_requested: true,
        },
    )
    .unwrap();
    let srv_ps = Arc::clone(&server);
    let cli_ps = Arc::clone(&client);
    let ps_task = tokio::spawn(async move {
        let _ =
            noxa_server::handle_priority_speaker(&srv_ps, &cli_ps, MSG_PRIORITY_SPEAKER, &ps_frame)
                .await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(150),
            noxa_server::handle_audio_state_set(&server, &probe, MSG_AUDIO_STATE_SET, &probe_frame),
        )
        .await
        .is_ok(),
        "role_metadata_mu must NOT be held while priority_speaker ack write is stalled"
    );
    let _ = read_next_frame(&mut probe_cli).await;
    ps_task.abort();

    // 2. write_voice_signal on a stalled socket also must NOT hold role_metadata_mu.
    let srv_sig = Arc::clone(&server);
    let cli_sig = Arc::clone(&client);
    let sig_task = tokio::spawn(async move {
        let _ = noxa_server::write_voice_signal(
            &srv_sig,
            &cli_sig,
            MSG_ICE_CANDIDATE,
            &IceCandidate {
                candidate: "a".repeat(256),
                sdp_mid: "0".to_string(),
                sdp_mline_index: 0,
                peer: String::new(),
            },
        )
        .await;
    });
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(150),
            noxa_server::handle_audio_state_set(&server, &probe, MSG_AUDIO_STATE_SET, &probe_frame),
        )
        .await
        .is_ok(),
        "role_metadata_mu must NOT be held while write_voice_signal is stalled"
    );
    let _ = read_next_frame(&mut probe_cli).await;
    sig_task.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn cr_finding4_group_call_async_resolution_runs_on_current_thread_runtime() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let call_store = MemCallStore::new();
    call_store.groups.lock().unwrap().insert(
        "grp-single-thread".to_string(),
        Conversation {
            id: "grp-single-thread".to_string(),
            members: vec![
                ConversationMember {
                    unique_id: "u-alice".to_string(),
                    pending: false,
                    ..Default::default()
                },
                ConversationMember {
                    unique_id: "u-offline".to_string(),
                    pending: false,
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let push = MockPushHook::new();
    push.reachable
        .lock()
        .unwrap()
        .insert("u-offline".to_string(), true);

    let ext = MediaExtension::builder().build_with(
        None,
        None,
        None,
        None,
        Some(call_store.clone()),
        Some(push.clone()),
        MediaE2eeConfig::default(),
    );
    let auth = MapAuthBackend::new(vec![
        (1, "u-alice", "Alice", "pw"),
        (2, "u-offline", "Offline", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc),
            authority: Some(authority),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (_alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;

    let grp_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            conversation_id: "grp-single-thread".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &grp_req)
        .await
        .unwrap();
    let call = loop {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            let res: CallResult = decode(Some(&f)).unwrap();
            break res.call.unwrap();
        }
    };
    assert_eq!(call.conversation_id, "grp-single-thread");
    assert_eq!(call.participants.len(), 2);

    drop(alice_cli);
    let _ = h_a.await;
}

#[tokio::test]
async fn cr_finding5_private_call_error_writes_release_state_and_metadata_locks() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let call_store = MemCallStore::new();
    let ext = MediaExtension::builder().build_with(
        None,
        None,
        None,
        None,
        Some(call_store.clone()),
        None,
        MediaE2eeConfig::default(),
    );
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc),
            authority: Some(authority),
            extension_dispatcher: Some(ext.clone()),
            ..Default::default()
        },
    );

    let signing = ed25519_dalek::SigningKey::from_bytes(&[0x51u8; 32]);
    let mut priv64 = [0u8; 64];
    priv64[..32].copy_from_slice(&signing.to_bytes());
    priv64[32..].copy_from_slice(signing.verifying_key().as_bytes());
    let enc_kp = noxa_e2ee::generate_x25519().unwrap();
    let enc32: [u8; 32] = enc_kp.public.as_slice().try_into().unwrap();
    let alice_dm_key = noxa_e2ee::sign_key_record("u-alice", &enc32, &priv64).unwrap();

    // Tiny unread duplex buffer so error write blocks in send_metadata_error_for.
    let (stalled_srv, _stalled_cli_unread) = duplex(8);
    let alice = Client::new(
        "c-call-stalled".to_string(),
        "127.0.0.1:44001".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(stalled_srv)),
    );
    alice.set_identity("u-alice", "Alice", 1, false);
    state.add_client(StateClient {
        client_id: "c-call-stalled".to_string(),
        user_id: 1,
        unique_id: "u-alice".to_string(),
        nickname: "Alice".to_string(),
        channel_id: 1,
        e2e_public_key: alice_dm_key,
        ..Default::default()
    });

    // Second healthy client whose `handle_audio_state_set` acquires `role_metadata_mu`.
    let (probe_srv, mut probe_cli) = duplex(4096);
    let probe = Client::new(
        "c-call-probe".to_string(),
        "127.0.0.1:44002".to_string(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(probe_srv)),
    );
    probe.set_identity("u-bob", "Bob", 2, false);
    state.add_client(StateClient {
        client_id: "c-call-probe".to_string(),
        user_id: 2,
        unique_id: "u-bob".to_string(),
        nickname: "Bob".to_string(),
        channel_id: 1,
        ..Default::default()
    });
    let probe_frame = encode(
        MSG_AUDIO_STATE_SET,
        &AudioStateSet {
            muted: true,
            deafened: false,
        },
    )
    .unwrap();

    // Target is offline with no push -> triggers the `call_result = Err(...)` error write path.
    let start_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "u-missing".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let srv_c = Arc::clone(&server);
    let ext_c = Arc::clone(&ext);
    let cli_c = Arc::clone(&alice);
    let start_task = tokio::spawn(async move {
        let _ = ext_c
            .dispatch_arc(&srv_c, &cli_c, MSG_CALL_REQUEST, &start_req)
            .await;
    });

    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            ext.private_calls().live_call("nonexistent")
        )
        .await
        .is_ok(),
        "PrivateCallsManager.state lock must be dropped BEFORE error write"
    );
    assert!(
        tokio::time::timeout(
            Duration::from_millis(150),
            noxa_server::handle_audio_state_set(&server, &probe, MSG_AUDIO_STATE_SET, &probe_frame),
        )
        .await
        .is_ok(),
        "role_metadata_mu must be dropped BEFORE private call error write"
    );
    let _ = read_next_frame(&mut probe_cli).await;
    start_task.abort();
}

#[tokio::test(flavor = "current_thread")]
async fn cr_finding6_webrtc_media_limits_committer_bounds_persist_by_deadline_on_current_thread() {
    use noxa_server::WebRtcMediaLimitsCommitter;

    let engine = noxa_webrtc::Engine::new_with_network(
        &[],
        false,
        noxa_webrtc::NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("engine");
    let router = noxa_webrtc::Router::new();
    let voice = noxa_webrtc::Voice::new(Arc::clone(&engine), Arc::clone(&router));
    let committer =
        WebRtcMediaLimitsCommitter::with_timeout(Arc::clone(&voice), Duration::from_millis(120));
    let target_bounds = VideoBounds {
        width: 1920,
        height: 1080,
    };

    let started = std::time::Instant::now();
    let err = committer
        .commit_video_limits(
            2_500_000,
            target_bounds,
            Box::new(|| Box::pin(std::future::pending::<Result<(), BackendError>>())),
        )
        .await
        .expect_err("hung persist() must time out strictly at deadline");
    let elapsed = started.elapsed();
    assert!(
        err.to_string().contains("deadline"),
        "expected deadline error, got: {err}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "commit_video_limits must not hang past deadline (took {elapsed:?})"
    );
    assert_eq!(
        engine.video_bounds(),
        VideoBounds::default(),
        "engine video bounds must stay unchanged on timed-out persist"
    );

    // Locks must be released immediately after timeout so a subsequent valid commit succeeds.
    committer
        .commit_video_limits(
            2_500_000,
            target_bounds,
            Box::new(|| Box::pin(async { Ok(()) })),
        )
        .await
        .expect("subsequent commit after timeout must succeed");
    assert_eq!(engine.video_bounds(), target_bounds);
}

#[tokio::test]
async fn cr_gh_major1_kick_ban_runs_extension_disconnect_cleanup() {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let call_store = MemCallStore::new();
    let auth = MapAuthBackend::new(vec![
        (1, "uid-alice", "Alice", "pw"),
        (2, "uid-bob", "Bob", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let mut builder = MediaExtension::builder();
    builder.voice = Some(Arc::clone(&voice) as Arc<dyn MediaVoiceBackend>);
    builder.private_call_store = Some(Arc::clone(&call_store) as Arc<dyn PrivateCallStore>);
    let ext = builder.build();
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (_bob, _bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 1).await;
    let alice_id = alice.id();

    let start_frame = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "uid-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &start_frame)
        .await
        .unwrap();
    let start_reply: CallResult = loop {
        let f = read_next_frame(&mut alice_cli).await;
        assert_ne!(
            f.msg_type,
            MSG_ERROR.raw(),
            "unexpected error on start: {:?}",
            decode::<WireError>(Some(&f))
        );
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break decode(Some(&f)).unwrap();
        }
    };
    let call_id = start_reply.call.unwrap().id;
    assert_eq!(
        ext.private_calls()
            .live_call(&call_id)
            .await
            .unwrap()
            .ended_at,
        0
    );

    // Simulate moderation kick/ban marking core disconnect cleanup complete
    // before the transport tear-down reaches `server.on_disconnect(&alice)`.
    alice.revoke_session();
    alice.mark_disconnect_cleaned();
    server.on_disconnect(&alice).await;

    assert!(
        voice
            .st
            .lock()
            .unwrap()
            .closed_peers
            .iter()
            .any(|p| p == &alice_id),
        "extension disconnect cleanup must close the extension-owned voice peer after kick/ban"
    );
    let after = ext.private_calls().live_call(&call_id).await.unwrap();
    assert_ne!(
        after.ended_at, 0,
        "extension disconnect cleanup must terminate the kicked user's active private call"
    );

    let prev_closes = voice.st.lock().unwrap().closed_peers.len();
    server.on_disconnect(&alice).await;
    assert_eq!(voice.st.lock().unwrap().closed_peers.len(), prev_closes);

    h_a.abort();
    h_b.abort();
}

#[tokio::test]
async fn cr_gh_major2_router_can_talk_gate_rejects_packets_without_speak() {
    use noxa_server::WebRtcMediaVoiceBackend;
    use noxa_webrtc::{MediaWriteError, RtpHeader, RtpPacket, SLOT_MIC, TrackReader, TrackWriter};

    struct OnePacketTrack {
        sent: std::sync::atomic::AtomicBool,
    }
    impl TrackReader for OnePacketTrack {
        fn read_rtp(&self) -> Option<RtpPacket> {
            if self.sent.swap(true, std::sync::atomic::Ordering::AcqRel) {
                return None;
            }
            Some(RtpPacket {
                header: RtpHeader {
                    version: 2,
                    payload_type: 111,
                    sequence_number: 1,
                    timestamp: 960,
                    ssrc: 12345,
                    ..Default::default()
                },
                payload: vec![0xF8, 0xFF, 0xFE],
                padding_size: 0,
            })
        }
        fn track_id(&self) -> &str {
            "mic-1"
        }
    }
    struct CountWriter {
        packets: Mutex<usize>,
    }
    impl TrackWriter for CountWriter {
        fn write_rtp(&self, _pkt: &RtpPacket) -> Result<(), MediaWriteError> {
            *self.packets.lock().unwrap() += 1;
            Ok(())
        }
    }

    let engine = noxa_webrtc::Engine::new_with_network(
        &[],
        false,
        noxa_webrtc::NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("engine");
    let router = noxa_webrtc::Router::new();
    let voice = noxa_webrtc::Voice::new(Arc::clone(&engine), Arc::clone(&router));
    let voice_backend = Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&voice)));

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Voice"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    // Role policy: @everyone has CONNECT only (NO SPEAK); user 1 (owner) has SPEAK.
    let auth = MapAuthBackend::new(vec![
        (1, "uid-owner", "Owner", "pw"),
        (42, "uid-nospeak", "NoSpeak", "pw"),
        (43, "uid-listener", "Listener", "pw"),
    ]);
    // Role policy: channel 1 exists, @everyone has VIEW_CHANNEL + CONNECT (NO SPEAK), user 1 (owner) has SPEAK.
    let mut policy = full_role_policy(1, 2, 42);
    policy.roles[0]
        .permissions
        .retain(|c| c != &Capability::SPEAK);
    let authority = Arc::new(StaticRoleAuthority::new(policy));
    let mut builder = MediaExtension::builder();
    builder.voice = Some(Arc::clone(&voice_backend) as Arc<dyn MediaVoiceBackend>);
    let ext = builder.build();
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    ext.install_voice_handlers(&server);

    let (muted_role, _r1, _, h1) = login_external_client(&server, &state, "NoSpeak", "pw", 1).await;
    let (speaker, _r2, _, h2) = login_external_client(&server, &state, "Owner", "pw", 1).await;
    let (listener, _r3, _, h3) = login_external_client(&server, &state, "Listener", "pw", 1).await;
    let nospeak_id = muted_role.id();
    let owner_id = speaker.id();
    let listener_id = listener.id();

    assert!(
        !ext.voice_state().can_talk(&server, &nospeak_id),
        "NoSpeak must fail can_talk"
    );
    assert!(
        ext.voice_state().can_talk(&server, &owner_id),
        "Owner must pass can_talk"
    );

    router.join_channel(1, &nospeak_id);
    router.join_channel(1, &owner_id);
    router.join_channel(1, &listener_id);
    router.join_channel(1, "tap-1");
    let out_writer = Arc::new(CountWriter {
        packets: Mutex::new(0),
    });
    router.add_output("tap-1", Arc::clone(&out_writer) as Arc<dyn TrackWriter>);

    let t1 = OnePacketTrack {
        sent: std::sync::atomic::AtomicBool::new(false),
    };
    router.read_loop(&nospeak_id, SLOT_MIC, &t1, 0);
    assert_eq!(
        *out_writer.packets.lock().unwrap(),
        0,
        "client without Capability::SPEAK must have microphone packets rejected by router"
    );

    let t2 = OnePacketTrack {
        sent: std::sync::atomic::AtomicBool::new(false),
    };
    router.read_loop(&owner_id, SLOT_MIC, &t2, 0);
    assert_eq!(
        *out_writer.packets.lock().unwrap(),
        1,
        "client with Capability::SPEAK must have microphone packets forwarded"
    );

    h1.abort();
    h2.abort();
    h3.abort();
}

#[tokio::test]
async fn cr_gh_major6_conversation_remove_ends_group_call_and_rejects_signal() {
    use noxa_netproto::{ConversationRequest, ConversationResult, MSG_CONVERSATION_REQUEST};
    use noxa_server::{
        ChatContentExtension, CompositeExtensionDispatcher, ContentStoreError, ConversationStore,
    };

    struct MemConvStore {
        members: Mutex<Vec<String>>,
    }
    #[async_trait]
    impl ConversationStore for MemConvStore {
        async fn create_conversation(
            &self,
            _uid: &str,
            _name: &str,
        ) -> Result<Conversation, ContentStoreError> {
            Err(ContentStoreError::Unavailable("unused".into()))
        }
        async fn change_conversation(
            &self,
            _uid: &str,
            req: &ConversationRequest,
        ) -> Result<(Vec<String>, bool), ContentStoreError> {
            let mut mems = self.members.lock().unwrap();
            let prev = mems.clone();
            if req.action == "remove" {
                mems.retain(|m| m != &req.target);
            }
            Ok((prev, false))
        }
        async fn send_conversation(
            &self,
            _uid: &str,
            _req: &ConversationRequest,
        ) -> Result<(i64, Vec<String>), ContentStoreError> {
            Err(ContentStoreError::Unavailable("unused".into()))
        }
        async fn mark_conversation_read(
            &self,
            _uid: &str,
            _id: &str,
            _message_id: i64,
        ) -> Result<(), ContentStoreError> {
            Ok(())
        }
        async fn read_conversations(
            &self,
            _uid: &str,
            _req: &ConversationRequest,
        ) -> Result<ConversationResult, ContentStoreError> {
            Ok(ConversationResult::default())
        }
    }

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let group_id = new_uuid_v4().unwrap();
    let call_store = MemCallStore::new();
    call_store.groups.lock().unwrap().insert(
        group_id.clone(),
        Conversation {
            id: group_id.clone(),
            members: vec![
                ConversationMember {
                    unique_id: "uid-alice".to_string(),
                    ..Default::default()
                },
                ConversationMember {
                    unique_id: "uid-bob".to_string(),
                    ..Default::default()
                },
                ConversationMember {
                    unique_id: "uid-carol".to_string(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        },
    );
    let auth = MapAuthBackend::new(vec![
        (1, "uid-alice", "Alice", "pw"),
        (2, "uid-bob", "Bob", "pw"),
        (3, "uid-carol", "Carol", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let mut media_builder = MediaExtension::builder();
    media_builder.private_call_store = Some(Arc::clone(&call_store) as Arc<dyn PrivateCallStore>);
    let media_ext = media_builder.build();

    let mut content_ext = ChatContentExtension::new();
    content_ext.conversation_store = Some(Arc::new(MemConvStore {
        members: Mutex::new(vec![
            "uid-alice".to_string(),
            "uid-bob".to_string(),
            "uid-carol".to_string(),
        ]),
    }));
    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::new(content_ext) as Arc<dyn ExtensionDispatcher>,
        Arc::clone(&media_ext) as Arc<dyn ExtensionDispatcher>,
    ]));

    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(Arc::clone(&composite) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();

    let (_alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (_bob, mut bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 1).await;
    let (_carol, _carol_cli, _, h_c) =
        login_external_client(&server, &state, "Carol", "pw", 1).await;

    let start = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            conversation_id: group_id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &start)
        .await
        .unwrap();
    let started: CallResult = loop {
        let f = read_next_frame(&mut alice_cli).await;
        assert_ne!(
            f.msg_type,
            MSG_ERROR.raw(),
            "unexpected error on group call start: {:?}",
            decode::<WireError>(Some(&f))
        );
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break decode(Some(&f)).unwrap();
        }
    };
    let call_id = started.call.unwrap().id;
    // The group list shows this call as running.
    let running = media_ext.private_calls().conversation_call_snapshot().await;
    assert_eq!(running.len(), 1);
    assert_eq!(running[0].conversation_id, group_id);

    let accept = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "accept".to_string(),
            id: call_id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_cli, &accept)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break;
        }
    }

    let remove = encode(
        MSG_CONVERSATION_REQUEST,
        &ConversationRequest {
            action: "remove".to_string(),
            id: group_id.clone(),
            target: "uid-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &remove)
        .await
        .unwrap();
    loop {
        let f = read_next_frame(&mut alice_cli).await;
        assert_ne!(
            f.msg_type,
            MSG_ERROR.raw(),
            "unexpected error on conversation remove: {:?}",
            decode::<WireError>(Some(&f))
        );
        if f.msg_type == noxa_netproto::MSG_CONVERSATION_RESULT.raw() {
            break;
        }
    }

    let sig = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "signal".to_string(),
            id: call_id.clone(),
            target: "uid-alice".to_string(),
            signal: STANDARD.encode([0x42u8; 48]),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_cli, &sig)
        .await
        .unwrap();
    let reply = loop {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == MSG_ERROR.raw() || f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break f;
        }
    };
    assert_eq!(
        reply.msg_type,
        MSG_ERROR.raw(),
        "removed conversation member must have subsequent group-call signals rejected"
    );
    let err: WireError = decode(Some(&reply)).unwrap();
    assert_eq!(
        err.code, ERR_CODE_PERMISSION_DENIED,
        "valid 48-byte signal after removal must fail with ERR_CODE_PERMISSION_DENIED, not malformed"
    );
    let live = media_ext.private_calls().live_call(&call_id).await.unwrap();
    assert_eq!(
        live.participant("uid-bob").unwrap().state,
        "left",
        "Bob's group call participation must transition to left after conversation removal"
    );

    h_a.abort();
    h_b.abort();
    h_c.abort();
}

#[tokio::test]
async fn cr_gh_minors_seat_undo_token_unicode_filter_delivered_rev_and_shutdown_hook() {
    let seats = MediaSeats::new();
    let id = MediaSeatId {
        principal: "u1".to_string(),
        device: "d1".to_string(),
    };
    let (old_undo, _) = seats.take(1, "c1", id.clone(), 64, None).unwrap();
    let (_move_undo, _) = seats.take(2, "c1", id.clone(), 64, None).unwrap();
    let (_back_undo, _) = seats.take(1, "c1", id.clone(), 64, None).unwrap();
    old_undo.undo();
    assert_eq!(
        seats.seat("c1"),
        1,
        "stale undo from an earlier reservation in channel 1 must not drop the newer reservation"
    );

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let audit = MemAudit::new();
    let voice = MockVoice::new();
    let auth = MapAuthBackend::new(vec![(10, "uid-ml", "Älice", "pw")]);
    let mut builder = MediaExtension::builder();
    builder.voice = Some(Arc::clone(&voice) as Arc<dyn MediaVoiceBackend>);
    let ext = builder.build();
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            audit: Some(Arc::clone(&audit) as Arc<dyn AuditStore>),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    let (cli, _r, _, h) = login_external_client(&server, &state, "Älice", "pw", 1).await;
    let cid = cli.id();
    ext.media_limits().mark_ready(&cid, true);
    ext.media_limits().complete_delivery(&cid, 3);
    assert!(
        !ext.media_limits()
            .begin_delivery(&cli, 3, Duration::from_secs(5)),
        "duplicate already-acknowledged revision must not re-arm delivery timer"
    );
    assert!(
        ext.media_limits()
            .begin_delivery(&cli, 4, Duration::from_secs(5)),
        "newer revision must still arm delivery"
    );

    voice.st.lock().unwrap().operator_diag = Some(VideoOperatorDiagnostics {
        sampled_at: 1,
        publications: vec![VideoOperatorPublication {
            publisher_id: cid.clone(),
            channel_id: 1,
            slot: SLOT_SCREEN.to_string(),
            generation: 1,
            ..Default::default()
        }],
        ..Default::default()
    });
    let resp = handle_stream_operator_diagnostics_http(
        &server,
        Some(voice.as_ref()),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "GET",
        "nickname=%C3%A4lice",
        &HashMap::new(),
    );
    assert_eq!(resp.status, 200);
    let body_text = String::from_utf8(resp.body).unwrap();
    assert!(
        body_text.contains("Älice"),
        "Unicode case-insensitive nickname filter must match Älice against %C3%A4lice: {body_text}"
    );

    let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
    ext.recordings()
        .start_notice(&server, 1, "uid-ml".to_string(), Some(rx))
        .await;
    server.shutdown(Duration::from_secs(1)).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        audit
            .list()
            .iter()
            .any(|(_, action, ..)| action == "recording_cleanup_incomplete"),
        "TcpServer::shutdown must signal RecordingNoticeManager shutdown and emit recording_cleanup_incomplete audit"
    );
    h.abort();
}

#[tokio::test]
async fn codex_p1_offer_sender_live_visibility_guard_and_signed_dm_key_private_call() {
    use noxa_server::WebRtcMediaVoiceBackend;

    let engine = noxa_webrtc::Engine::new_with_network(
        &[],
        false,
        noxa_webrtc::NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("engine");
    let router = noxa_webrtc::Router::new();
    let webrtc_voice = noxa_webrtc::Voice::new(Arc::clone(&engine), Arc::clone(&router));
    let voice_backend = Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&webrtc_voice)));

    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Lobby"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let call_store = MemCallStore::new();
    let auth = MapAuthBackend::new(vec![
        (1, "uid-alice", "Alice", "pw"),
        (3, "uid-bob", "Bob", "pw"),
    ]);
    let authority = Arc::new(StaticRoleAuthority::new(full_role_policy(1, 2, 3)));
    let mut builder = MediaExtension::builder();
    builder.voice = Some(Arc::clone(&voice_backend) as Arc<dyn MediaVoiceBackend>);
    builder.private_call_store = Some(Arc::clone(&call_store) as Arc<dyn PrivateCallStore>);
    let ext = builder.build();
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    ext.install_voice_handlers(&server);

    let (alice, mut alice_cli, _, h_a) =
        login_external_client(&server, &state, "Alice", "pw", 1).await;
    let (bob, mut bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 1).await;
    let alice_id = alice.id();
    let bob_id = bob.id();

    // 1. Codex P1 #2: Live publisher guard immediately reflects visibility changes
    // on the real noxa-webrtc Router (Alice toggling invisible hides her publication
    // and denies watch_video for non-admin Bob without waiting for another offer).
    router.join_channel(1, &alice_id);
    router.join_channel(1, &bob_id);
    let pub_gen = router
        .publish_video(&alice_id, SLOT_SCREEN, 0, true)
        .expect("publish video");
    let watch_sess = router.video_watch_session(&bob_id);
    assert_eq!(
        router.video_publications(&bob_id).len(),
        1,
        "visible publisher must be visible to same-channel subscriber"
    );
    assert!(
        router
            .watch_video(
                &bob_id,
                &alice_id,
                SLOT_SCREEN,
                pub_gen,
                1,
                watch_sess,
                true
            )
            .is_ok()
    );
    state.set_status(&alice_id, "invisible", "");
    assert!(
        router.video_publications(&bob_id).is_empty(),
        "live publisher guard must immediately hide invisible publisher from non-admin viewer"
    );
    assert!(
        router
            .watch_video(
                &bob_id,
                &alice_id,
                SLOT_SCREEN,
                pub_gen,
                2,
                watch_sess,
                true
            )
            .is_err(),
        "live publisher guard must immediately block watch_video when publisher turns invisible"
    );
    state.set_status(&alice_id, "online", "");

    // 2. Codex P1 #3: Private calls use Client::dm_key_record() (populated by e2e_handlers.rs).
    let signing = ed25519_dalek::SigningKey::from_bytes(&[0x55u8; 32]);
    let mut priv64 = [0u8; 64];
    priv64[..32].copy_from_slice(&signing.to_bytes());
    priv64[32..].copy_from_slice(signing.verifying_key().as_bytes());
    let enc_kp = noxa_e2ee::generate_x25519().unwrap();
    let enc32: [u8; 32] = enc_kp.public.as_slice().try_into().unwrap();
    let signed_alice = noxa_e2ee::sign_key_record("uid-alice", &enc32, &priv64).unwrap();
    alice.set_dm_key_record(signed_alice.clone());

    let start_frame = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "uid-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut alice_cli, &start_frame)
        .await
        .unwrap();
    let start_res: CallResult = loop {
        let f = read_next_frame(&mut alice_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break decode(Some(&f)).unwrap();
        }
    };
    let call = start_res.call.unwrap();
    assert_eq!(
        call.participant("uid-alice").unwrap().public_key,
        signed_alice,
        "private call must bind authenticated session's signed DM key record from Client"
    );

    // 3. Codex P1 #1: MediaExtension::install_voice_handlers installs OfferSenderFn
    // and invoking it delivers MSG_WEBRTC_OFFER with the renegotiation SDP to the peer.
    let mock_voice = MockVoice::new();
    let mut mock_builder = MediaExtension::builder();
    mock_builder.voice = Some(Arc::clone(&mock_voice) as Arc<dyn MediaVoiceBackend>);
    let mock_ext = mock_builder.build();
    mock_ext.install_voice_handlers(&server);
    let sender = mock_voice
        .st
        .lock()
        .unwrap()
        .offer_sender
        .clone()
        .expect("install_voice_handlers must install offer_sender");
    assert!(sender("nonexistent-client", "v=0\r\n").is_err());
    sender(&bob_id, "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\n").expect("offer sender succeeds");
    let offer_frame = loop {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == MSG_WEBRTC_OFFER.raw() {
            break f;
        }
    };
    let wire_offer: WebRTCOffer = decode(Some(&offer_frame)).unwrap();
    assert_eq!(wire_offer.sdp, "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\n");

    h_a.abort();
    h_b.abort();
}

#[tokio::test]
async fn cr_review2_all_findings_recording_loopback_preview_diag_connecting_limits_and_calls() {
    use noxa_server::{
        ExtensionDispatcher as _, MediaLimitsCommitter, PersistMediaLimitsFn,
        WebRtcMediaVoiceBackend, broadcast_channel_updated, is_direct_loopback,
    };
    use std::net::{IpAddr, Ipv6Addr};

    // 1. Minor #5: Canonicalize IPv4-mapped IPv6 loopback addresses.
    let empty_hdrs = HashMap::new();
    assert!(is_direct_loopback(
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        &empty_hdrs
    ));
    assert!(is_direct_loopback(
        IpAddr::V6(Ipv6Addr::LOCALHOST),
        &empty_hdrs
    ));
    assert!(is_direct_loopback(
        "::ffff:127.0.0.1".parse().unwrap(),
        &empty_hdrs
    ));
    assert!(!is_direct_loopback(
        "::ffff:192.0.2.1".parse().unwrap(),
        &empty_hdrs
    ));

    // 2. Minor #6 + Minor #1: Generation-bound preview timestamp + WebRtcMediaVoiceBackend diagnostics.
    let engine = noxa_webrtc::Engine::new_with_network(
        &[],
        false,
        noxa_webrtc::NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..Default::default()
        },
    )
    .expect("engine");
    let router = noxa_webrtc::Router::new();
    let webrtc_voice = noxa_webrtc::Voice::new(Arc::clone(&engine), Arc::clone(&router));
    let voice_backend = Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&webrtc_voice)));
    router.join_channel(1, "pub-1");
    router.join_channel(1, "sub-1");
    let g1 = router.publish_video("pub-1", SLOT_SCREEN, 0, true).unwrap();
    router.revoke_video("pub-1", SLOT_SCREEN);
    let g2 = router.publish_video("pub-1", SLOT_SCREEN, 0, true).unwrap();
    assert_ne!(g1, g2);
    // Stale g1 timestamp update must NOT pollute g2's publication.
    router.set_video_preview_timestamp_ms("pub-1", SLOT_SCREEN, g1, 999_999);
    let pubs = router.video_publications("sub-1");
    assert_eq!(pubs.len(), 1);
    assert_eq!(pubs[0].generation, g2);
    assert_eq!(
        pubs[0].preview_at, 0,
        "stale generation must not write preview_at onto newer publication"
    );
    router.set_video_preview_timestamp_ms("pub-1", SLOT_SCREEN, g2, 123_456);
    assert_eq!(router.video_publications("sub-1")[0].preview_at, 123_456);

    // Production diagnostics adapter reports real data instead of inherited defaults.
    assert!(voice_backend.supports_stream_diagnostics());
    let sdiag = voice_backend
        .stream_diagnostics(
            "sub-1",
            "pub-1",
            SLOT_SCREEN,
            g2,
            router.video_watch_session("sub-1"),
        )
        .expect("stream diagnostics");
    assert_eq!(sdiag.publisher_id, "pub-1");
    assert_eq!(sdiag.generation, g2);
    let op = voice_backend
        .video_operator_diagnostics()
        .expect("operator snapshot");
    assert_eq!(op.publications.len(), 1);
    assert_eq!(op.publications[0].publisher_id, "pub-1");
    let vdiag = voice_backend
        .voice_diagnostics("pub-1")
        .expect("voice diagnostics");
    assert_eq!(vdiag.connection_state, "disconnected");
    // Nothing is sent and nobody is connected: no made-up route or capture.
    let route = StreamRouteRequest {
        publisher_id: "pub-1".to_string(),
        slot: SLOT_SCREEN.to_string(),
        generation: g2,
        ssrc: 1234,
        route_token: "tok".to_string(),
    };
    assert!(voice_backend.stream_route_diagnostics(&route).is_err());
    let timing = StreamTimingRequest {
        route,
        peer_id: "pub-1".to_string(),
        ingress_started_at: 1,
    };
    for action in ["arm", "read", "stop"] {
        assert!(
            voice_backend
                .stream_timing_diagnostics(&timing, action)
                .is_err()
        );
    }

    // 3. Major #4 (parent_id + order_index in recording channel_updated),
    //    Major #5 (RECORD_CHANNEL revocation stops active recording),
    //    Minor #4 (dropped done sender on shutdown completes instead of incomplete audit),
    //    Minor #2 (VoiceConnecting decorates build_role_snapshot).
    let state = Arc::new(StateManager::new());
    let mut nested = make_channel(10, "Nested");
    nested.parent_id = 1;
    nested.order_index = 4;
    state.add_channel(make_channel(1, "Root"));
    state.add_channel(nested);
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let audit = MemAudit::new();
    let recorder = MockRecorder::new();
    let auth = MapAuthBackend::new(vec![
        (1, "uid-owner", "Owner", "pw"),
        (2, "uid-mod", "Mod", "pw"),
        (3, "uid-bob", "Bob", "pw"),
    ]);
    let policy = full_role_policy(1, 2, 3);
    let eval = noxa_authorization::RoleEvaluator::new(policy.clone()).unwrap();
    let authority = Arc::new(StaticRoleAuthority::new(policy));
    let call_store = MemCallStore::new();
    let settings = MemSettings::new();

    let mut mb = MediaExtension::builder();
    mb.voice = Some(Arc::clone(&voice_backend) as Arc<dyn MediaVoiceBackend>);
    mb.recorder = Some(Arc::clone(&recorder) as Arc<dyn MediaRecorderBackend>);
    mb.private_call_store = Some(Arc::clone(&call_store) as Arc<dyn PrivateCallStore>);
    let ext = mb.build();
    let server = TcpServer::new(
        Config::default(),
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority),
            audit: Some(audit.clone()),
            settings: Some(settings.clone()),
            extension_dispatcher: Some(Arc::clone(&ext) as Arc<dyn ExtensionDispatcher>),
            ..Default::default()
        },
    );
    server.mark_running_for_external();
    ext.install_voice_handlers(&server);

    let (_owner_c, _owner_cli, _, h_o) =
        login_external_client(&server, &state, "Owner", "pw", 10).await;
    let (bob_c, mut bob_cli, _, h_b) = login_external_client(&server, &state, "Bob", "pw", 1).await;

    // Major #4: broadcast_channel_updated includes parent_id and order_index.
    let mut tap_rx = bc.register("tap-cu").expect("register broadcast tap");
    broadcast_channel_updated(&server, 10);
    let raw = tap_rx.try_recv().expect("channel_updated broadcast");
    let text = String::from_utf8_lossy(&raw);
    bc.unregister("tap-cu");
    assert!(
        text.contains("\"parent_id\":1") && text.contains("\"order_index\":4"),
        "channel_updated must include parent_id and order_index: {text}"
    );

    // Minor #2: VoiceConnecting marks member on channel join and decorates live build_role_snapshot.
    ext.on_channel_joined(&server, &bob_c.id());
    let snap = server.build_role_snapshot(&eval, bob_c.user_id(), &bob_c.unique_id());
    let bob_in_snap = snap
        .root_channels
        .iter()
        .flat_map(|c| c.clients.iter())
        .find(|m| m.client_id == bob_c.id())
        .expect("bob in snapshot");
    assert!(
        bob_in_snap.connecting,
        "build_role_snapshot must decorate connecting=true for joining member"
    );
    ext.voice_state()
        .connecting
        .on_peer_state(&server, &bob_c.id(), true);
    let snap_after = server.build_role_snapshot(&eval, bob_c.user_id(), &bob_c.unique_id());
    let bob_after = snap_after
        .root_channels
        .iter()
        .flat_map(|c| c.clients.iter())
        .find(|m| m.client_id == bob_c.id())
        .expect("bob in snapshot");
    assert!(
        !bob_after.connecting,
        "connecting must clear once peer state becomes connected"
    );

    // Major #5: Removing RECORD_CHANNEL via policy reconcile stops active recording & clears owner.
    let started = recorder.start(10).await.unwrap();
    {
        let _g = ext.recordings().lock_handle().lock().await;
        ext.recordings().set_owner(10, 2);
        ext.recordings()
            .start_notice(&server, 10, "Mod".to_string(), started.done)
            .await;
    }
    assert!(ext.recordings().has_active_notice(10));
    // Reconcile against a policy where user 2 (Moderator) lost RECORD_CHANNEL.
    let mut no_rec_policy = full_role_policy(1, 2, 3);
    for role in &mut no_rec_policy.roles {
        if role.id == 2 {
            role.permissions
                .retain(|c| *c != Capability::RECORD_CHANNEL);
        }
    }
    let no_rec_eval = noxa_authorization::RoleEvaluator::new(no_rec_policy).unwrap();
    ext.on_policy_reconcile(&server, &no_rec_eval).await;
    assert!(
        !ext.recordings().has_active_notice(10),
        "policy reconciliation must stop active recording when owner loses RECORD_CHANNEL"
    );
    assert!(ext.recordings().owner(10).is_none());

    // Major #6: MediaLimitsManager reconciles uncertain timeout when DB actually committed.
    struct TimeoutAfterCommitCommitter {
        applied: Mutex<Vec<i64>>,
    }
    #[async_trait]
    impl MediaLimitsCommitter for TimeoutAfterCommitCommitter {
        async fn commit_video_limits(
            &self,
            bitrate: i64,
            _bounds: VideoBounds,
            persist: PersistMediaLimitsFn,
        ) -> Result<(), BackendError> {
            persist().await?;
            let mut list = self.applied.lock().unwrap();
            if list.is_empty() {
                list.push(-1); // simulate timeout after DB commit on first call
                return Err(BackendError::Internal(
                    "context deadline exceeded".to_string(),
                ));
            }
            list.push(bitrate);
            Ok(())
        }
    }
    let flaky_committer: Arc<dyn MediaLimitsCommitter> = Arc::new(TimeoutAfterCommitCommitter {
        applied: Mutex::new(Vec::new()),
    });
    let saved_limits = MediaLimits {
        video_max_bitrate: 3_500_000,
        video_max_width: 1920,
        video_max_height: 1080,
    };
    let res = ext
        .media_limits()
        .save_media_limits(&server, Some(&flaky_committer), "Owner", saved_limits)
        .await
        .expect("reconciliation must recover committed limits after timeout");
    assert_eq!(res.limits, saved_limits);
    assert_eq!(ext.media_limits().snapshot(&server).limits, saved_limits);

    // Major #7 & #8: Lock-free call persistence + never reusing revision after uncertain save.
    let signing = ed25519_dalek::SigningKey::from_bytes(&[0x66u8; 32]);
    let mut priv64 = [0u8; 64];
    priv64[..32].copy_from_slice(&signing.to_bytes());
    priv64[32..].copy_from_slice(signing.verifying_key().as_bytes());
    let enc_kp = noxa_e2ee::generate_x25519().unwrap();
    let enc32: [u8; 32] = enc_kp.public.as_slice().try_into().unwrap();
    let signed_owner = noxa_e2ee::sign_key_record("uid-owner", &enc32, &priv64).unwrap();
    let signed_bob = noxa_e2ee::sign_key_record("uid-bob", &enc32, &priv64).unwrap();
    _owner_c.set_dm_key_record(signed_owner);
    bob_c.set_dm_key_record(signed_bob);

    // Slow store save (250ms) must NOT hold server.role_metadata_mu (concurrent
    // MSG_SET_STATUS from Bob completes immediately in < 150ms!).
    *call_store.save_delay.lock().unwrap() = Some(Duration::from_millis(250));
    let start_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "start".to_string(),
            target: "uid-bob".to_string(),
            ..Default::default()
        },
    )
    .unwrap();
    let srv_bg = Arc::clone(&server);
    let owner_bg = Arc::clone(&_owner_c);
    let start_task = tokio::spawn(async move {
        let _ = srv_bg.dispatch(&owner_bg, &start_req).await;
    });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let status_req = encode(
        noxa_netproto::MSG_SET_STATUS,
        &noxa_netproto::SetStatus {
            status: "away".to_string(),
            message: "checking lock freedom".to_string(),
            ack_requested: true,
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_cli, &status_req)
        .await
        .unwrap();
    let status_elapsed = std::time::Instant::now();
    tokio::time::timeout(Duration::from_millis(150), async {
        loop {
            let f = read_next_frame(&mut bob_cli).await;
            if f.msg_type == noxa_netproto::MSG_STATUS_SAVED.raw() {
                break;
            }
        }
    })
    .await
    .expect(
        "MSG_SET_STATUS (which acquires role_metadata_mu) must not block behind slow call save",
    );
    assert!(status_elapsed.elapsed() < Duration::from_millis(150));
    start_task.await.unwrap();
    *call_store.save_delay.lock().unwrap() = None;

    let call_id = call_store
        .saved
        .lock()
        .unwrap()
        .keys()
        .next()
        .cloned()
        .expect("call saved");

    // Simulate accept committing to store at revision 2 before returning an ack failure.
    *call_store.fail_after_commit.lock().unwrap() = true;
    let accept_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "accept".to_string(),
            id: call_id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_cli, &accept_req)
        .await
        .unwrap();
    let acc_reply = loop {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == MSG_ERROR.raw() {
            break f;
        }
    };
    assert_eq!(acc_reply.msg_type, MSG_ERROR.raw());
    assert_eq!(
        call_store
            .saved
            .lock()
            .unwrap()
            .get(&call_id)
            .unwrap()
            .revision,
        2,
        "simulated uncertain save actually committed revision 2"
    );

    // Subsequent decline MUST NOT reuse revision 2 — it must advance to revision 3
    // and overwrite storage cleanly so live and stored call both match (ended_at > 0).
    let decline_req = encode(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "decline".to_string(),
            id: call_id.clone(),
            ..Default::default()
        },
    )
    .unwrap();
    noxa_server::write_frame_async(&mut bob_cli, &decline_req)
        .await
        .unwrap();
    let dec_reply = loop {
        let f = read_next_frame(&mut bob_cli).await;
        if f.msg_type == noxa_netproto::MSG_CALL_RESULT.raw() {
            break f;
        }
    };
    let dec_res: CallResult = decode(Some(&dec_reply)).unwrap();
    let live_declined = dec_res.call.unwrap();
    let stored_declined = call_store
        .saved
        .lock()
        .unwrap()
        .get(&call_id)
        .cloned()
        .unwrap();
    assert_eq!(
        live_declined.revision, 3,
        "decline after uncertain save at rev 2 must advance to rev 3"
    );
    assert_eq!(stored_declined.revision, 3);
    assert_ne!(stored_declined.ended_at, 0);
    assert_eq!(
        stored_declined.participant("uid-bob").unwrap().state,
        "declined"
    );

    // Minor #4: Dropped completion sender on shutdown completes cleanly (no incomplete audit).
    let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
    {
        let _g = ext.recordings().lock_handle().lock().await;
        ext.recordings()
            .start_notice(&server, 1, "Owner".to_string(), Some(done_rx))
            .await;
    }
    drop(done_tx); // sender dropped without sending value -> treated as completed!
    server.shutdown(Duration::from_secs(2)).await.ok();
    assert!(
        !audit
            .list()
            .iter()
            .any(|(_, act, ..)| act == "recording_cleanup_incomplete"),
        "dropped completion sender must not emit recording_cleanup_incomplete"
    );

    h_o.abort();
    h_b.abort();
}

/// Server with one client `c1` in channel 1 and a policy that can change.
struct SlowVoice {
    server: Arc<TcpServer>,
    voice: Arc<MockVoice>,
    authority: Arc<noxa_server::InMemoryRoleAuthority>,
    state: Arc<StateManager>,
    client: Arc<Client>,
    page: DuplexStream,
    probe: Arc<Client>,
    _probe_page: DuplexStream,
}

fn slow_voice() -> SlowVoice {
    let state = Arc::new(StateManager::new());
    state.add_channel(make_channel(1, "Main"));
    let bc = Broadcaster::new(Some(Arc::clone(&state)), Observers::default());
    let voice = MockVoice::new();
    let authority = Arc::new(noxa_server::InMemoryRoleAuthority::new(full_role_policy(
        1, 2, 3,
    )));
    let ext = MediaExtension::builder().build_with(
        Some(voice.clone()),
        None,
        None,
        None,
        None,
        None,
        MediaE2eeConfig::default(),
    );
    let server = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(bc.clone()),
            authority: Some(authority.clone()),
            extension_dispatcher: Some(ext),
            ..Default::default()
        },
    );
    let (client, page, _) = make_client(&state, &bc, "c1", "u-carol", "Carol", 3, 1);
    let (probe, _probe_page, _) = make_client(&state, &bc, "c2", "u-bob", "Bob", 2, 1);
    SlowVoice {
        server,
        voice,
        authority,
        state,
        client,
        page,
        probe,
        _probe_page,
    }
}

impl SlowVoice {
    fn send<T: noxa_netproto::WireEncode>(
        &self,
        kind: noxa_netproto::MessageType,
        body: &T,
    ) -> tokio::task::JoinHandle<()> {
        let (server, client) = (Arc::clone(&self.server), Arc::clone(&self.client));
        let frame = encode(kind, body).unwrap();
        tokio::spawn(async move { server.dispatch(&client, &frame).await.unwrap() })
    }

    /// Another member is served, although that needs `role_metadata_mu`.
    async fn others_are_served(&self) {
        let frame = encode(
            MSG_AUDIO_STATE_SET,
            &AudioStateSet {
                muted: true,
                deafened: false,
            },
        )
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            noxa_server::handle_audio_state_set(
                &self.server,
                &self.probe,
                MSG_AUDIO_STATE_SET,
                &frame,
            ),
        )
        .await
        .expect("everybody waits for the negotiation of one client")
        .unwrap();
    }
}

fn sdp_offer() -> WebRTCOffer {
    WebRTCOffer {
        sdp: "v=0-offer".to_string(),
        ..Default::default()
    }
}

/// A slow negotiation keeps nobody else waiting, and a permission that is taken
/// away meanwhile is enforced after it: no peer is left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_offer_holds_up_nobody_and_is_ended_by_a_revoked_permission() {
    use noxa_server::RolePolicyAuthority as _;

    let mut t = slow_voice();
    let (release, gate) = std::sync::mpsc::channel();
    *t.voice.offer_gate.lock().unwrap() = Some(gate);
    let (voice, state) = (t.voice.clone(), t.state.clone());
    let (reconciled, mut on_reconciled) = tokio::sync::mpsc::unbounded_channel();
    t.authority
        .set_reconcile(Some(Arc::new(move |_, after| {
            assert!(!after.evaluate(3, 1, &Capability::CONNECT).allowed);
            state.leave_channel("c1").unwrap();
            voice.close_peer("c1");
            let _ = reconciled.send(());
            Ok(())
        })))
        .await;

    let offer = t.send(MSG_WEBRTC_OFFER, &sdp_offer());
    while t.voice.st.lock().unwrap().offers.is_empty() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A candidate found meanwhile waits for the negotiation, but alone.
    let (server, client) = (Arc::clone(&t.server), Arc::clone(&t.client));
    let candidate = tokio::spawn(async move {
        let found = IceCandidate {
            candidate: "candidate:1".to_string(),
            ..Default::default()
        };
        noxa_server::write_voice_signal(&server, &client, MSG_ICE_CANDIDATE, &found).await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.others_are_served().await;

    let mut everyone = full_role_policy(1, 2, 3).roles.remove(0);
    everyone.permissions.retain(|p| *p != Capability::CONNECT);
    let authority = Arc::clone(&t.authority);
    let change = tokio::spawn(async move {
        authority
            .change_role_policy_validated(
                1,
                RoleChange {
                    kind: RoleChangeKind::ROLE_UPDATE,
                    expected_revision: 1,
                    role: everyone,
                    ..Default::default()
                },
                None,
            )
            .await
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        on_reconciled.try_recv().is_err(),
        "the permission was enforced in the middle of the negotiation"
    );

    release.send(()).unwrap();
    offer.await.unwrap();
    change.await.unwrap().unwrap();
    candidate.await.unwrap().unwrap();
    on_reconciled.recv().await.unwrap();
    assert_eq!(t.voice.st.lock().unwrap().closed_peers, ["c1"]);

    // The next offer is refused before it reaches the media server.
    t.send(MSG_WEBRTC_OFFER, &sdp_offer()).await.unwrap();
    assert_eq!(t.voice.st.lock().unwrap().offers.len(), 1);
    let mut kinds = Vec::new();
    while kinds.last() != Some(&MSG_ERROR.raw()) {
        kinds.push(read_next_frame(&mut t.page).await.msg_type);
    }
}
