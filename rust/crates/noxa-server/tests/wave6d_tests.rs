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
use noxa_authorization::{Capability, ChannelPolicy, Role, RoleMember, RolePolicy};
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
    MSG_ICE_CANDIDATE, MSG_MEDIA_LIMITS_CHANGED, MSG_MEDIA_LIMITS_SAVED, MSG_MEDIA_LIMITS_SET,
    MSG_POSITION_UPDATE, MSG_PRIORITY_SPEAKER, MSG_RECORDING_CONTROL, MSG_RELAY_REQUEST,
    MSG_RELAY_RESPONSE, MSG_SCREEN_SHARE, MSG_VIDEO_QUALITY, MSG_VIDEO_STREAM_CONTROL,
    MSG_VOICE_QUEUE_REQUEST, MSG_VOICE_TELEMETRY, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER,
    MSG_WHISPER_SET, MediaControlSaved, MediaLimitsChanged, MediaLimitsSaved, MediaLimitsSet,
    PEER_NATIVE, PositionUpdate, PrioritySpeaker, RecordingControl, RelayRequest, RelayResponse,
    ScreenShare, TrackSlot, VideoOperatorDiagnostics, VideoOperatorPublication,
    VideoOperatorViewer, VideoQuality, VideoSenderDiagnostics, VideoStreamControl,
    VideoStreamDiagnostics, VideoStreamLayerDiagnostics, VideoStreamResult,
    VoiceIngressDiagnostics, VoiceMediaPath, VoiceQueueRequest, VoiceQueueResult,
    VoiceReceiverDiagnostics, VoiceSenderDiagnostics, VoiceServerTrack, VoiceTelemetry,
    VoiceTransportDiagnostics, WebRTCAnswer, WebRTCOffer, WhisperSet, decode, encode,
};
use noxa_server::{
    AuditStore, BackendError, CallPushNotice, ChannelLifecycleBackend, Client, Deps, DispatchError,
    ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE,
    EVENT_AUDIO_STATE_CHANGED, EVENT_MEDIA_DEVICE_CHANGED, EVENT_PRIVATE_CALL,
    EVENT_PRIVATE_CALL_SIGNAL, EVENT_SPEAKING_CHANGED, EVENT_STREAM_UPLOAD_CHANGED,
    EVENT_STREAM_WATCH_STARTED, EVENT_VOICE_QUEUE_CHANGED, EVENT_WHISPER, ExtensionDispatcher,
    MEDIA_E2EE_MAX_VOICE, MEDIA_LIMITS_NOTIFICATION, MediaE2eeConfig, MediaExtension,
    MediaLimitsCommitter, MediaRecorderBackend, MediaSeatId, MediaSeats, MediaVoiceBackend,
    PersistMediaLimitsFn, PrivateCallStore, PrivateCallsManager, PushNotifyHook,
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
    supports_native: bool,
    supports_source: bool,
    supports_codec: bool,
    supports_hevc: bool,
    supports_recovery: bool,
    supports_diag: bool,
}

struct MockVoice {
    st: Mutex<MockVoiceState>,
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
}

impl MockRecorder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            active: Mutex::new(HashMap::new()),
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

    fn stop(&self, channel_id: i64) -> Result<(), BackendError> {
        if self.active.lock().unwrap().remove(&channel_id).is_some() {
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
}

impl MemCallStore {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            saved: Mutex::new(HashMap::new()),
            groups: Mutex::new(HashMap::new()),
        })
    }
}

#[async_trait]
impl PrivateCallStore for MemCallStore {
    async fn save_private_call(&self, call: &CallSession) -> Result<(), BackendError> {
        let mut map = self.saved.lock().unwrap();
        if let Some(existing) = map.get(&call.id)
            && call.revision <= existing.revision
        {
            return Ok(());
        }
        map.insert(call.id.clone(), call.clone());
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
        build: Box<dyn FnOnce(&Conversation) -> Result<CallSession, BackendError> + Send>,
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
        let call = build(&group)?;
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
) -> (
    Arc<Client>,
    DuplexStream,
    tokio::sync::mpsc::Receiver<Vec<u8>>,
) {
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

    // resolve_talk busy-gate caching.
    let mut last: Option<TalkDecision> = None;
    assert!(resolve_talk(&mut last, 1, true, None));
    assert!(resolve_talk(
        &mut last,
        1,
        false,
        Some(&noxa_authorization::Error::Unavailable(None))
    ));
    assert!(!resolve_talk(
        &mut last,
        2,
        false,
        Some(&noxa_authorization::Error::Unavailable(None))
    ));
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
    let op_resp = handle_stream_operator_diagnostics_http(&server, Some(voice.as_ref()), "GET", "");
    assert_eq!(op_resp.status, 200);
    let route_405 =
        handle_stream_route_diagnostics_http(&server, Some(voice.as_ref()), "POST", &rq);
    assert_eq!(route_405.status, 405);
    let v_405 = handle_voice_diagnostics_http(
        &server,
        ext.voice_state(),
        Some(voice.as_ref()),
        "POST",
        "",
        "",
    );
    assert_eq!(v_405.status, 405);
    let v_400 = handle_voice_diagnostics_http(
        &server,
        ext.voice_state(),
        Some(voice.as_ref()),
        "GET",
        "a",
        "b",
    );
    assert_eq!(v_400.status, 400);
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

    // Verify full Wave 6D capability advertisement.
    let caps = ext.capabilities(&server);
    for expected in [
        CAPABILITY_AUDIO_STATE,
        CAPABILITY_VOICE_TELEMETRY,
        CAPABILITY_STREAM_VIDEO_QUALITY,
        CAPABILITY_STREAM_DIAGNOSTICS,
        CAPABILITY_STREAM_SOURCE_QUALITY,
        CAPABILITY_STREAM_CODEC,
        CAPABILITY_STREAM_HEVC,
        CAPABILITY_STREAM_CODEC_REFRESH,
        CAPABILITY_STREAM_RECEIVER_RECOVERY,
        CAPABILITY_NATIVE_MEDIA_PEER,
        CAPABILITY_MEDIA_E2EE,
        CAPABILITY_MANAGED_RELAY,
    ] {
        assert!(caps.contains(&expected), "missing capability {expected}");
    }

    // UUID helpers & canonical DM key.
    let id = new_uuid_v4();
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
    let stale_id = new_uuid_v4();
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
