//! Voice signaling, native publish-only peer, connecting indicator, voice
//! telemetry & diagnostics, voice hand-raise queue, self audio state, whisper,
//! priority speaker, screen share, 3D position relay, recording control, and
//! role publisher guard (port of `voice.go`, `voice_connecting.go`,
//! `voice_diagnostics.go`, `voice_queue.go`, `audio_state.go`,
//! `native_peer.go`, `role_media_controls.go`, and `role_publishers.go`).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use noxa_authorization::{Capability, Error as AuthzError, RoleEvaluator};
use noxa_broadcast::{ChannelNode, TreeSnapshot};
use noxa_netproto::{
    AudioStateSaved, AudioStateSet, Frame, IceCandidate, MAX_VOICE_TELEMETRY_BYTES,
    MAX_WHISPER_TARGETS, MEDIA_E2EE_REASON_RECORDING, MEDIA_E2EE_REASON_WHISPER,
    MSG_AUDIO_STATE_SAVED, MSG_ICE_CANDIDATE, MSG_PRIORITY_SPEAKER, MSG_SCREEN_SHARE,
    MSG_VIDEO_QUALITY, MSG_VOICE_QUEUE_RESULT, MSG_WEBRTC_ANSWER, MSG_WHISPER_SET,
    MediaControlSaved, MediaE2eeChannelFull, MessageType, PEER_NATIVE, PositionUpdate,
    PrioritySpeaker, RecordingControl, ScreenShare, VideoOperatorDiagnostics, VideoQuality,
    VideoStreamDiagnostics, VoiceClientReport, VoiceCorrelatedPath, VoiceDiagnostics,
    VoiceHistoryPoint, VoiceMediaPath, VoiceQueueRequest, VoiceQueueResult,
    VoiceReceiverDiagnostics, VoiceTelemetry, VoiceTransportDiagnostics, WebRTCAnswer, WebRTCOffer,
    WhisperSet, WireEncode, decode,
};
use noxa_state::Client as StateClient;
use noxa_webrtc::{
    CanTalkFn, CanVideoFn, LocalCandidateCallback, OfferSenderFn, OnSpeakingFn,
    PeerConnectedCallback, PeerError, PublisherAccess, PublisherGuardFn, SLOT_SCREEN,
    StreamRouteDiagnostics, StreamRouteRequest, StreamTimingDiagnostics, StreamTimingRequest,
    UpstreamTimingSession, VideoPublication, Voice as WebRtcVoice, native_peer_id, now_time,
    unix_milli,
};
use serde::Serialize;

use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_CONFLICT, ERR_CODE_MALFORMED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, ROLE_RESYNC_DELIVERY, TcpServer,
    event_envelope,
};
use crate::media_e2ee::{
    MediaE2eeConfig, MediaSeats, RecordingNoticeManager, acknowledge_media_control,
    media_e2ee_error,
};
use crate::stream_diagnostics::{DiagnosticHttpResponse, is_direct_loopback};

// --- Broadcast Event Constants ---

pub const EVENT_SPEAKING_CHANGED: &str = "speaking_changed";
pub const EVENT_POSITION: &str = "position";
pub const EVENT_PRIORITY_SPEAKER_CHANGED: &str = "priority_speaker_changed";
pub const EVENT_WHISPER: &str = "whisper";
pub const EVENT_AUDIO_STATE_CHANGED: &str = "audio_state_changed";
pub const EVENT_VOICE_QUEUE_CHANGED: &str = "voice_queue_changed";
pub const EVENT_SCREENSHARE_CHANGED: &str = "screenshare_changed";

/// Grace window after which an unestablished voice peer clears its
/// `"connecting"` mark (`voiceConnectGrace` in `voice_connecting.go`).
pub const VOICE_CONNECT_GRACE: Duration = Duration::from_secs(15);

/// Minimum interval between voice telemetry reports per channel epoch.
pub const VOICE_TELEMETRY_MIN_INTERVAL: Duration = Duration::from_secs(2);

/// Maximum voice history samples retained per session.
pub const MAX_VOICE_HISTORY_POINTS: usize = 60;

/// Retention window for voice history samples (5 minutes).
pub const VOICE_HISTORY_WINDOW_MS: i64 = 300_000;

/// Staleness threshold for client voice reports (15 seconds).
pub const VOICE_REPORT_STALE_MS: i64 = 15_000;

/// Minimum interval between 3D position updates per client (150 ms).
pub const POSITION_UPDATE_MIN_INTERVAL: Duration = Duration::from_millis(150);

/// Maximum clients returned in a single `/debug/voice` response.
pub const MAX_VOICE_DIAGNOSTICS_CLIENTS: usize = 256;

// --- Event Payloads ---

#[derive(Debug, Clone, Serialize)]
pub struct WhisperEvent {
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub channel_id: i64,
    pub from_client_id: String,
    pub from_unique_id: String,
    pub from_nickname: String,
    pub speaking: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PrioritySpeakerEvent {
    pub client_id: String,
    pub channel_id: i64,
    pub active: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct SpeakingEvent {
    pub client_id: String,
    #[serde(skip_serializing_if = "is_zero_i64")]
    pub channel_id: i64,
    pub speaking: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub whisper: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct PositionEvent {
    pub context: String,
    pub channel_id: i64,
    pub client_id: String,
    pub x: f64,
    pub y: f64,
    pub z: f64,
}

#[derive(Debug, Clone, Serialize)]
struct ScreenshareEvent {
    client_id: String,
    channel_id: i64,
    active: bool,
    #[serde(skip_serializing_if = "is_zero_i64")]
    max_height: i64,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

// --- Voice / Recorder Backend Traits for Wave 6D ---

/// Signaling error kinds returned by [`MediaVoiceBackend`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceBackendError {
    OfferCollision,
    PeerReset,
    NoPeer,
    NativeSlot(String),
    Other(String),
}

impl std::fmt::Display for VoiceBackendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OfferCollision => f.write_str("offer collision"),
            Self::PeerReset => f.write_str("peer reset"),
            Self::NoPeer => f.write_str("no active peer"),
            Self::NativeSlot(msg) | Self::Other(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for VoiceBackendError {}

impl From<PeerError> for VoiceBackendError {
    fn from(err: PeerError) -> Self {
        match err {
            PeerError::OfferCollision => Self::OfferCollision,
            PeerError::PeerReset(_) => Self::PeerReset,
            PeerError::NoPeer => Self::NoPeer,
            PeerError::NativeSlot => Self::NativeSlot(err.to_string()),
            other => Self::Other(other.to_string()),
        }
    }
}

/// Full WebRTC signaling, video stream, preview, and diagnostics backend
/// consumed by Wave 6D handlers. Implemented by [`WebRtcMediaVoiceBackend`]
/// over `Arc<noxa_webrtc::Voice>`.
#[allow(clippy::too_many_arguments)]
pub trait MediaVoiceBackend: Send + Sync {
    fn handle_offer(
        &self,
        client_id: &str,
        offer_sdp: &str,
        on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, VoiceBackendError>;

    fn handle_answer(&self, client_id: &str, answer_sdp: &str) -> Result<(), VoiceBackendError>;

    fn add_ice_candidate(
        &self,
        peer_id: &str,
        candidate: &str,
        sdp_mid: &str,
        mline_index: u16,
    ) -> Result<(), VoiceBackendError>;

    fn declare_track_slots(&self, _client_id: &str, _slots: &HashMap<String, String>) {}

    fn set_whisper(&self, client_id: &str, client_ids: &[&str], channel_ids: &[i64], active: bool);

    fn whisper_targets(&self, _client_id: &str) -> Vec<String> {
        Vec::new()
    }

    fn set_video_quality(&self, client_id: &str, quality: &str) -> Result<(), String>;

    fn set_stream_video_quality(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        quality: &str,
    ) -> Result<(), String>;

    fn set_publisher_guard(&self, guard: Option<PublisherGuardFn>);

    fn set_handlers(&self, _can_talk: Option<CanTalkFn>, _on_speaking: Option<OnSpeakingFn>) {}

    fn set_video_handlers(&self, _can_video: Option<CanVideoFn>) {}

    fn set_offer_sender(&self, _sender: Option<OfferSenderFn>) {}

    fn set_peer_state_handler(&self, _cb: PeerConnectedCallback) {}

    fn close_peer(&self, client_id: &str);

    // --- Native media peer (native_peer.go) ---

    fn supports_native_peer(&self) -> bool {
        false
    }

    fn handle_native_offer(
        &self,
        _client_id: &str,
        _offer_sdp: &str,
        _slots: &HashMap<String, String>,
        _on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, VoiceBackendError> {
        Err(VoiceBackendError::Other(
            "native media peer unavailable".to_string(),
        ))
    }

    fn close_native_peer(&self, _client_id: &str) -> Result<(), VoiceBackendError> {
        Ok(())
    }

    // --- Video stream publications, watches & previews ---

    fn video_publications(&self, subscriber: &str) -> Vec<VideoPublication>;

    fn video_watch_session(&self, subscriber: &str) -> u64;

    fn publish_video(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
    ) -> Result<u64, String>;

    fn supports_source_quality(&self) -> bool {
        false
    }

    fn publish_video_with_mode(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        _mode: &str,
    ) -> Result<u64, String> {
        self.publish_video(publisher, slot, generation, active)
    }

    fn supports_single_codec(&self) -> bool {
        false
    }

    fn publish_video_with_codecs(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        _codecs: &[&str],
    ) -> Result<u64, String> {
        self.publish_video_with_mode(publisher, slot, generation, active, mode)
    }

    fn watch_video(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
    ) -> Result<bool, String>;

    fn watch_video_with_codecs(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
        _codecs: &[&str],
    ) -> Result<bool, String> {
        self.watch_video(
            subscriber, publisher, slot, generation, revision, session, active,
        )
    }

    fn supports_hevc(&self) -> bool {
        false
    }

    fn publish_video_with_formats(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
        _hevc_level: u8,
        _codec_revision: u64,
    ) -> Result<u64, String> {
        self.publish_video_with_codecs(publisher, slot, generation, active, mode, codecs)
    }

    fn watch_video_with_formats(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
        codecs: &[&str],
        _hevc_level: u8,
    ) -> Result<bool, String> {
        self.watch_video_with_codecs(
            subscriber, publisher, slot, generation, revision, session, active, codecs,
        )
    }

    fn supports_receiver_recovery(&self) -> bool {
        false
    }

    fn reset_stream_receiver(
        &self,
        _subscriber: &str,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
        _session: u64,
        _revision: u64,
    ) -> Result<(), String> {
        Err("receiver recovery is unavailable".to_string())
    }

    fn request_viewer_keyframe(&self, _subscriber: &str, _publisher: &str, _slot: &str) -> bool {
        false
    }

    fn set_video_preview(
        &self,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
        _jpeg: &[u8],
    ) -> Result<(), String> {
        Err("video preview unavailable".to_string())
    }

    fn video_preview(
        &self,
        _subscriber: &str,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
    ) -> Result<(Vec<u8>, i64), String> {
        Err("video preview unavailable".to_string())
    }

    // --- Diagnostics ---

    fn supports_stream_diagnostics(&self) -> bool {
        false
    }

    fn stream_diagnostics(
        &self,
        _subscriber: &str,
        _publisher: &str,
        _slot: &str,
        _generation: u64,
        _session: u64,
    ) -> Result<VideoStreamDiagnostics, String> {
        Err("stream diagnostics unavailable".to_string())
    }

    fn video_operator_diagnostics(&self) -> Option<VideoOperatorDiagnostics> {
        None
    }

    fn voice_diagnostics(&self, _client_id: &str) -> Option<VoiceTransportDiagnostics> {
        None
    }

    fn stream_route_diagnostics(
        &self,
        _req: &StreamRouteRequest,
    ) -> Result<StreamRouteDiagnostics, String> {
        Err("route unavailable".to_string())
    }

    fn stream_timing_diagnostics(
        &self,
        _req: &StreamTimingRequest,
        _action: &str,
    ) -> Result<StreamTimingDiagnostics, String> {
        Err("timing unavailable".to_string())
    }
}

/// Production [`MediaVoiceBackend`] adapter wrapping `Arc<noxa_webrtc::Voice>`.
pub struct WebRtcMediaVoiceBackend {
    voice: Arc<WebRtcVoice>,
}

impl WebRtcMediaVoiceBackend {
    #[must_use]
    pub fn new(voice: Arc<WebRtcVoice>) -> Self {
        Self { voice }
    }

    #[must_use]
    pub fn inner(&self) -> &Arc<WebRtcVoice> {
        &self.voice
    }
}

impl MediaVoiceBackend for WebRtcMediaVoiceBackend {
    fn handle_offer(
        &self,
        client_id: &str,
        offer_sdp: &str,
        on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, VoiceBackendError> {
        self.voice
            .handle_offer(client_id, offer_sdp, on_local_candidate)
            .map_err(VoiceBackendError::from)
    }

    fn handle_answer(&self, client_id: &str, answer_sdp: &str) -> Result<(), VoiceBackendError> {
        self.voice
            .handle_answer(client_id, answer_sdp)
            .map_err(VoiceBackendError::from)
    }

    fn add_ice_candidate(
        &self,
        peer_id: &str,
        candidate: &str,
        sdp_mid: &str,
        mline_index: u16,
    ) -> Result<(), VoiceBackendError> {
        self.voice
            .add_ice_candidate(peer_id, candidate, sdp_mid, mline_index)
            .map_err(VoiceBackendError::from)
    }

    fn declare_track_slots(&self, client_id: &str, slots: &HashMap<String, String>) {
        self.voice.declare_track_slots(client_id, slots);
    }

    fn set_whisper(&self, client_id: &str, client_ids: &[&str], channel_ids: &[i64], active: bool) {
        self.voice
            .set_whisper(client_id, client_ids, channel_ids, active);
    }

    fn whisper_targets(&self, client_id: &str) -> Vec<String> {
        self.voice.whisper_targets(client_id)
    }

    fn set_video_quality(&self, client_id: &str, quality: &str) -> Result<(), String> {
        self.voice.set_video_quality(client_id, quality)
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
        self.voice
            .set_stream_video_quality(subscriber, publisher, slot, generation, session, quality)
    }

    fn set_publisher_guard(&self, guard: Option<PublisherGuardFn>) {
        self.voice.router().set_publisher_guard(guard);
    }

    fn set_handlers(&self, can_talk: Option<CanTalkFn>, on_speaking: Option<OnSpeakingFn>) {
        self.voice.set_handlers(can_talk, on_speaking);
    }

    fn set_video_handlers(&self, can_video: Option<CanVideoFn>) {
        self.voice.set_video_handlers(can_video);
    }

    fn set_offer_sender(&self, sender: Option<OfferSenderFn>) {
        self.voice.set_offer_sender(sender);
    }

    fn set_peer_state_handler(&self, cb: PeerConnectedCallback) {
        self.voice.set_peer_state_handler(cb);
    }

    fn close_peer(&self, client_id: &str) {
        self.voice.close_peer(client_id);
    }

    fn supports_native_peer(&self) -> bool {
        true
    }

    fn handle_native_offer(
        &self,
        client_id: &str,
        offer_sdp: &str,
        slots: &HashMap<String, String>,
        on_local_candidate: Option<LocalCandidateCallback>,
    ) -> Result<String, VoiceBackendError> {
        self.voice
            .handle_native_offer(client_id, offer_sdp, slots, on_local_candidate)
            .map_err(VoiceBackendError::from)
    }

    fn close_native_peer(&self, client_id: &str) -> Result<(), VoiceBackendError> {
        self.voice.close_native_peer(client_id);
        Ok(())
    }

    fn video_publications(&self, subscriber: &str) -> Vec<VideoPublication> {
        self.voice.video_publications(subscriber)
    }

    fn video_watch_session(&self, subscriber: &str) -> u64 {
        self.voice.video_watch_session(subscriber)
    }

    fn publish_video(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
    ) -> Result<u64, String> {
        self.voice
            .publish_video(publisher, slot, generation, active)
            .map_err(|e| e.to_string())
    }

    fn supports_source_quality(&self) -> bool {
        true
    }

    fn publish_video_with_mode(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
    ) -> Result<u64, String> {
        self.voice
            .publish_video_with_mode(publisher, slot, generation, active, mode)
            .map_err(|e| e.to_string())
    }

    fn supports_single_codec(&self) -> bool {
        true
    }

    fn publish_video_with_codecs(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
    ) -> Result<u64, String> {
        self.publish_video_with_formats(publisher, slot, generation, active, mode, codecs, 0, 0)
    }

    fn supports_hevc(&self) -> bool {
        true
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
        self.voice
            .publish_video_with_formats(
                publisher,
                slot,
                generation,
                active,
                mode,
                codecs,
                hevc_level,
                codec_revision,
            )
            .map_err(|e| e.to_string())
    }

    fn watch_video(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
    ) -> Result<bool, String> {
        self.voice
            .watch_video(
                subscriber, publisher, slot, generation, revision, session, active,
            )
            .map_err(|e| e.to_string())
    }

    fn watch_video_with_codecs(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
        codecs: &[&str],
    ) -> Result<bool, String> {
        self.watch_video_with_formats(
            subscriber, publisher, slot, generation, revision, session, active, codecs, 0,
        )
    }

    fn watch_video_with_formats(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
        codecs: &[&str],
        hevc_level: u8,
    ) -> Result<bool, String> {
        self.voice
            .watch_video_with_formats(
                subscriber, publisher, slot, generation, revision, session, active, codecs,
                hevc_level,
            )
            .map_err(|e| e.to_string())
    }

    fn supports_receiver_recovery(&self) -> bool {
        true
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
        self.voice
            .reset_stream_receiver(subscriber, publisher, slot, generation, session, revision)
            .map_err(|e| e.to_string())
    }

    fn request_viewer_keyframe(&self, subscriber: &str, publisher: &str, slot: &str) -> bool {
        self.voice
            .request_viewer_keyframe(subscriber, publisher, slot)
    }

    fn set_video_preview(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        jpeg: &[u8],
    ) -> Result<(), String> {
        let pubs = self.voice.video_publications(publisher);
        let active = |p: &str, s: &str, g: u64| {
            pubs.iter()
                .any(|item| item.publisher_id == p && item.slot == s && item.generation == g)
        };
        let now = now_time();
        {
            let cache = self
                .voice
                .router()
                .video_previews()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            cache
                .set_video_preview(publisher, slot, generation, jpeg, now, active)
                .map_err(|e| e.to_string())?;
        }
        self.voice.router().set_video_preview_timestamp_ms(
            publisher,
            slot,
            generation,
            unix_milli(now),
        );
        Ok(())
    }

    fn supports_stream_diagnostics(&self) -> bool {
        true
    }

    fn stream_diagnostics(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
    ) -> Result<VideoStreamDiagnostics, String> {
        let valid = self
            .voice
            .video_publications(subscriber)
            .into_iter()
            .any(|p| p.publisher_id == publisher && p.slot == slot && p.generation == generation);
        if !valid {
            return Err("stream publication not found".to_string());
        }
        Ok(VideoStreamDiagnostics {
            publisher_id: publisher.to_string(),
            slot: slot.to_string(),
            generation,
            session,
            sampled_at: unix_milli(now_time()),
            ..Default::default()
        })
    }

    fn video_operator_diagnostics(&self) -> Option<VideoOperatorDiagnostics> {
        let (sampled_at, truncated, raw_pubs) =
            self.voice.router().video_operator_diagnostics_snapshot(
                noxa_netproto::MAX_VIDEO_OPERATOR_PUBLICATIONS,
                noxa_netproto::MAX_VIDEO_OPERATOR_VIEWERS,
            );
        let publications = raw_pubs
            .into_iter()
            .map(
                |(publisher_id, slot, generation, channel_id, viewers_truncated, raw_viewers)| {
                    let viewers = raw_viewers
                        .into_iter()
                        .map(
                            |(client_id, output_exists)| noxa_netproto::VideoOperatorViewer {
                                client_id,
                                watching: true,
                                output_exists,
                                output_active: output_exists,
                                ..Default::default()
                            },
                        )
                        .collect();
                    noxa_netproto::VideoOperatorPublication {
                        publisher_id,
                        slot,
                        generation,
                        channel_id,
                        viewers,
                        viewers_truncated,
                        ..Default::default()
                    }
                },
            )
            .collect();
        Some(VideoOperatorDiagnostics {
            sampled_at,
            publications,
            truncated,
        })
    }

    fn voice_diagnostics(&self, client_id: &str) -> Option<VoiceTransportDiagnostics> {
        let conn_state = self
            .voice
            .engine()
            .peer_connection(client_id)
            .map(|pc| format!("{:?}", pc.connection_state()).to_ascii_lowercase())
            .unwrap_or_else(|| "disconnected".to_string());
        let receiver_reports = self
            .voice
            .router()
            .voice_receiver_reports(client_id)
            .into_iter()
            .map(|(publisher_id, slot)| noxa_netproto::VoiceServerTrack {
                publisher_id,
                slot,
                ..Default::default()
            })
            .collect();
        Some(VoiceTransportDiagnostics {
            connection_state: conn_state,
            receiver_reports,
            paths: Vec::new(),
        })
    }

    fn stream_route_diagnostics(
        &self,
        req: &StreamRouteRequest,
    ) -> Result<StreamRouteDiagnostics, String> {
        let Some(channel_id) = self.voice.router().channel_of(&req.publisher_id) else {
            return Err("stream route unavailable".to_string());
        };
        let active = self
            .voice
            .video_publications(&req.publisher_id)
            .into_iter()
            .any(|p| {
                p.publisher_id == req.publisher_id
                    && p.slot == req.slot
                    && (req.generation == 0 || p.generation == req.generation)
            });
        if !active {
            return Err("stream route unavailable".to_string());
        }
        Ok(StreamRouteDiagnostics {
            sampled_at: unix_milli(now_time()),
            publisher_id: req.publisher_id.clone(),
            slot: req.slot.clone(),
            generation: req.generation,
            channel_id,
            ssrc: req.ssrc,
            rid: String::new(),
            ingress_started_at: 0,
            peer_id: req.publisher_id.clone(),
            route_token: req.route_token.clone(),
            local: Default::default(),
            remote: Default::default(),
        })
    }

    fn stream_timing_diagnostics(
        &self,
        req: &StreamTimingRequest,
        action: &str,
    ) -> Result<StreamTimingDiagnostics, String> {
        let now = now_time();
        let mut guard = self
            .voice
            .router()
            .timing_diagnostic()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match action {
            "start" => {
                let sess = UpstreamTimingSession::new(req.clone(), now, false);
                let snap = sess.snapshot(now);
                *guard = Some(sess);
                Ok(snap)
            }
            "stop" => {
                let Some(sess) = guard.as_ref() else {
                    return Err("timing unavailable".to_string());
                };
                sess.stop("operator_stop", now);
                Ok(sess.snapshot(now))
            }
            "read" | "" => {
                let Some(sess) = guard.as_ref() else {
                    return Err("timing unavailable".to_string());
                };
                Ok(sess.snapshot(now))
            }
            other => Err(format!("unsupported timing action: {other}")),
        }
    }

    fn video_preview(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
    ) -> Result<(Vec<u8>, i64), String> {
        let authorized = self
            .voice
            .video_publications(subscriber)
            .iter()
            .any(|item| {
                item.publisher_id == publisher && item.slot == slot && item.generation == generation
            });
        let cache = self
            .voice
            .router()
            .video_previews()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match cache
            .video_preview(publisher, slot, generation, authorized)
            .map_err(|e| e.to_string())?
        {
            Some(pair) => Ok(pair),
            None => Ok((Vec::new(), 0)),
        }
    }
}

/// Started channel recording session returned by [`MediaRecorderBackend::start`].
pub struct StartedRecording {
    pub file_path: String,
    pub done: Option<tokio::sync::oneshot::Receiver<()>>,
}

/// Recording start/stop backend for `handle_recording_control`.
#[async_trait]
pub trait MediaRecorderBackend: Send + Sync {
    async fn start(&self, channel_id: i64) -> Result<StartedRecording, BackendError>;
    fn stop(&self, channel_id: i64) -> Result<(), BackendError>;
}

/// Async recording start operation executed under [`ChannelLifecycleBackend::with_channel_lifecycle`].
pub type ChannelLifecycleStartFn = Box<
    dyn FnOnce() -> Pin<Box<dyn Future<Output = Result<StartedRecording, BackendError>> + Send>>
        + Send,
>;

/// Channel existence / lifecycle lock hook (`WithChannelLifecycle` in `voice.go`).
#[async_trait]
pub trait ChannelLifecycleBackend: Send + Sync {
    /// Checks whether `channel_id` currently exists.
    async fn channel_exists(&self, channel_id: i64) -> bool;

    /// Executes `op` serialized against channel deletion. Returns
    /// `Err(BackendError::NotFound)` if the channel does not exist.
    async fn with_channel_lifecycle(
        &self,
        channel_id: i64,
        op: ChannelLifecycleStartFn,
    ) -> Result<StartedRecording, BackendError> {
        if !self.channel_exists(channel_id).await {
            return Err(BackendError::NotFound);
        }
        let started = op().await?;
        if !self.channel_exists(channel_id).await {
            return Err(BackendError::NotFound);
        }
        Ok(started)
    }
}

// --- Role Channel Lease Helpers (role_media_controls.go + role_publishers.go) ---

/// Acquires `role_metadata_mu` and either shared (`read_only`) or exclusive
/// `client.role_action_mu`, refreshes the `RoleEvaluator` under the locks,
/// validates channel membership & `capability` (when `active` is true), runs
/// `effect` purely in-memory, and releases both locks before returning so
/// callers perform socket writes outside `role_metadata_mu`.
pub(crate) async fn run_with_role_channel_lease<T, F, Fut>(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    capability: &Capability,
    active: bool,
    read_only: bool,
    effect: F,
) -> Result<Option<T>, DispatchError>
where
    F: FnOnce(Option<RoleEvaluator>, i64) -> Fut,
    Fut: Future<Output = Result<T, DispatchError>>,
{
    let outcome = {
        let _meta = server.role_metadata_mu.lock().await;
        let _action_read = if read_only {
            Some(client.read_role_action().await)
        } else {
            None
        };
        let _action_write = if read_only {
            None
        } else {
            Some(client.lock_role_action().await)
        };

        let check: Result<(Option<RoleEvaluator>, i64), AuthzError> = (|| {
            let evaluator = if server.deps.authority.is_some() {
                Some(server.require_role_session(client)?)
            } else {
                None
            };
            let state = server
                .deps
                .state
                .as_ref()
                .ok_or(AuthzError::Unavailable(None))?;
            let (channel_id, _) = state
                .client_channel_state(&client.id())
                .ok_or(AuthzError::RoleForbidden)?;
            if active {
                if channel_id <= 0 || client.rules_blocked() {
                    return Err(AuthzError::RoleForbidden);
                }
                if let Some(ref eval) = evaluator
                    && !eval
                        .evaluate(client.user_id(), channel_id, capability)
                        .allowed
                {
                    return Err(AuthzError::RoleForbidden);
                }
            }
            Ok((evaluator, channel_id))
        })();

        match check {
            Ok((evaluator, channel_id)) => Ok(effect(evaluator, channel_id).await),
            Err(err) => Err(err),
        }
    };

    match outcome {
        Ok(res) => res.map(Some),
        Err(err) => {
            server.send_role_error(client, origin, err).await?;
            Ok(None)
        }
    }
}

/// Acquires `role_metadata_mu` and either shared (`read_only`) or exclusive
/// `client.role_action_mu`, refreshes the `RoleEvaluator` under the locks,
/// validates channel membership & `capability` (when `active` is true), and
/// executes `effect`. Drops both locks before writing slow role errors.
pub async fn with_role_channel_lease<F, Fut>(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    capability: &Capability,
    active: bool,
    read_only: bool,
    effect: F,
) -> Result<(), DispatchError>
where
    F: FnOnce(Option<RoleEvaluator>, i64) -> Fut,
    Fut: Future<Output = Result<(), DispatchError>>,
{
    let _ = run_with_role_channel_lease(
        server, client, origin, capability, active, read_only, effect,
    )
    .await?;
    Ok(())
}

/// Sends an asynchronous signaling frame (`ICECandidate`, renegotiation offer)
/// after re-acquiring a fresh shared channel lease (`writeVoiceSignal` in
/// `role_media_controls.go`). Releases `role_metadata_mu` before writing to the
/// client socket so a slow peer never stalls server-wide metadata operations.
pub async fn write_voice_signal<T: WireEncode>(
    server: &TcpServer,
    client: &Client,
    kind: MessageType,
    body: &T,
) -> Result<(), DispatchError> {
    if server.deps.authority.is_some() && server.require_role_session(client).is_err() {
        return Ok(());
    }
    let authorized = {
        let _meta = server.role_metadata_mu.lock().await;
        let _action = client.read_role_action().await;
        let Some(state) = server.deps.state.as_ref() else {
            return Ok(());
        };
        let Some((channel_id, _)) = state.client_channel_state(&client.id()) else {
            return Ok(());
        };
        if channel_id <= 0 || client.rules_blocked() {
            false
        } else if server.deps.authority.is_some() {
            server.require_role_session(client).is_ok_and(|eval| {
                eval.evaluate(client.user_id(), channel_id, &Capability::CONNECT)
                    .allowed
            })
        } else {
            true
        }
    };
    if !authorized {
        return Ok(());
    }
    server.write_message(client, kind, body).await
}

#[derive(Debug, Clone)]
struct RoleMediaIdentity {
    user_id: i64,
    unique_id: String,
    invisible: bool,
    blocked: bool,
}

/// Installs an immutable memoized `PublisherGuardFn` onto `voice` serialized
/// by `publisher_guard_mu` (`refreshRolePublishers` in `role_publishers.go`).
pub fn refresh_role_publishers(
    server: &TcpServer,
    voice: &dyn MediaVoiceBackend,
    publisher_guard_mu: &Mutex<()>,
    evaluator: &RoleEvaluator,
) {
    let Some(state) = server.deps.state.as_ref() else {
        return;
    };
    let _guard = publisher_guard_mu.lock().unwrap_or_else(|e| e.into_inner());
    let mut identities = HashMap::new();
    for member in state.list_clients() {
        let Some(client) = server.client_by_id(&member.client_id) else {
            continue;
        };
        if !client.is_authed() {
            continue;
        }
        identities.insert(
            client.id(),
            RoleMediaIdentity {
                user_id: client.user_id(),
                unique_id: client.unique_id(),
                invisible: state.presence_hidden(&member),
                blocked: client.rules_blocked(),
            },
        );
    }

    type EvalCache = RwLock<HashMap<(i64, i64, String), bool>>;
    let srv_weak = server.self_arc().as_ref().map(Arc::downgrade);
    let eval = evaluator.clone();
    let cache: Arc<EvalCache> = Arc::new(RwLock::new(HashMap::new()));
    let guard_fn: PublisherGuardFn = Arc::new(move |pair: PublisherAccess| {
        if pair.channel_id <= 0 || pair.subscriber_channel_id <= 0 {
            return false;
        }
        // When backed by a live `Arc<TcpServer>`, consult current presence
        // (invisible/status changes), rules_blocked/revocation, and live policy
        // evaluator so visibility or policy changes take effect immediately
        // without waiting for another signaling offer.
        if let Some(srv) = srv_weak.as_ref().and_then(|w| w.upgrade()) {
            let Some(sm) = srv.deps.state.as_ref() else {
                return false;
            };
            let (Some(s_cli), Some(s_mem)) = (
                srv.client_by_id(&pair.publisher_id),
                sm.get_client(&pair.publisher_id),
            ) else {
                return false;
            };
            let (Some(r_cli), Some(_r_mem)) = (
                srv.client_by_id(&pair.subscriber_id),
                sm.get_client(&pair.subscriber_id),
            ) else {
                return false;
            };
            if !s_cli.is_authed()
                || !r_cli.is_authed()
                || s_cli.rules_blocked()
                || r_cli.rules_blocked()
            {
                return false;
            }
            let live_eval = match srv.try_role_evaluator() {
                Ok(e) => e,
                Err(AuthzError::Busy) => eval.clone(),
                Err(_) => return false,
            };
            let s_uid = s_cli.user_id();
            let r_uid = r_cli.user_id();
            if !live_eval
                .evaluate(s_uid, pair.channel_id, &Capability::CONNECT)
                .allowed
                || !live_eval
                    .evaluate(r_uid, pair.subscriber_channel_id, &Capability::CONNECT)
                    .allowed
                || !live_eval
                    .evaluate(r_uid, pair.channel_id, &Capability::VIEW_CHANNEL)
                    .allowed
            {
                return false;
            }
            if sm.presence_hidden(&s_mem)
                && s_cli.unique_id() != r_cli.unique_id()
                && !live_eval
                    .evaluate(r_uid, 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed
            {
                return false;
            }
            return pair.channel_id == pair.subscriber_channel_id
                || (live_eval
                    .evaluate(s_uid, pair.channel_id, &Capability::WHISPER)
                    .allowed
                    && live_eval
                        .evaluate(s_uid, pair.subscriber_channel_id, &Capability::WHISPER)
                        .allowed);
        }

        let Some(sender) = identities.get(&pair.publisher_id) else {
            return false;
        };
        let Some(receiver) = identities.get(&pair.subscriber_id) else {
            return false;
        };
        if sender.blocked || receiver.blocked {
            return false;
        }
        let allowed = |uid: i64, ch: i64, cap: &Capability| -> bool {
            let key = (uid, ch, cap.as_str().to_string());
            if let Some(&res) = cache.read().unwrap_or_else(|e| e.into_inner()).get(&key) {
                return res;
            }
            let res = eval.evaluate(uid, ch, cap).allowed;
            cache
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, res);
            res
        };
        if !allowed(sender.user_id, pair.channel_id, &Capability::CONNECT)
            || !allowed(
                receiver.user_id,
                pair.subscriber_channel_id,
                &Capability::CONNECT,
            )
            || !allowed(receiver.user_id, pair.channel_id, &Capability::VIEW_CHANNEL)
        {
            return false;
        }
        if sender.invisible
            && sender.unique_id != receiver.unique_id
            && !allowed(receiver.user_id, 0, &Capability::VIEW_CONNECTION_INFO)
        {
            return false;
        }
        pair.channel_id == pair.subscriber_channel_id
            || (allowed(sender.user_id, pair.channel_id, &Capability::WHISPER)
                && allowed(
                    sender.user_id,
                    pair.subscriber_channel_id,
                    &Capability::WHISPER,
                ))
    });
    voice.set_publisher_guard(Some(guard_fn));
}

// --- Talk / Video Per-Packet Cached Decisions (voice.go) ---

/// Cached per-packet authorization decision reused only while the policy gate
/// is momentarily busy (`talkDecision` in `voice.go`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TalkDecision {
    pub channel_id: i64,
    pub allowed: bool,
}

/// Evaluates one `Speak`/`Video` decision with busy-gate caching (`resolveTalk`
/// in `voice.go`).
pub fn resolve_talk(
    last: &mut Option<TalkDecision>,
    channel_id: i64,
    allowed: bool,
    err: Option<&AuthzError>,
) -> bool {
    match err {
        None => {
            *last = Some(TalkDecision {
                channel_id,
                allowed,
            });
            allowed
        }
        Some(AuthzError::Busy) => {
            last.is_some_and(|prev| prev.channel_id == channel_id && prev.allowed)
        }
        Some(_) => {
            *last = None;
            false
        }
    }
}

// --- Voice Connecting Indicator (voice_connecting.go) ---

/// Tracks which channel members are still connecting their WebRTC voice peer
/// (`voiceConnecting` in `voice_connecting.go`).
#[derive(Debug, Clone, Default)]
pub struct VoiceConnecting {
    since: Arc<Mutex<HashMap<String, Instant>>>,
    connected: Arc<Mutex<HashSet<String>>>,
}

impl VoiceConnecting {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Reports whether `client_id`'s SFU peer has reported `connected`.
    #[must_use]
    pub fn is_connected(&self, client_id: &str) -> bool {
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(client_id)
    }

    /// Marks `client_id` as connecting and schedules automatic expiry after
    /// [`VOICE_CONNECT_GRACE`].
    pub fn mark(&self, server: &Arc<TcpServer>, client_id: &str, announce: bool) {
        self.mark_with_grace(server, client_id, announce, VOICE_CONNECT_GRACE);
    }

    /// Marks `client_id` as connecting with a custom grace duration (useful for
    /// fast deterministic tests).
    pub fn mark_with_grace(
        &self,
        server: &Arc<TcpServer>,
        client_id: &str,
        announce: bool,
        grace: Duration,
    ) {
        let now = Instant::now();
        {
            let mut map = self.since.lock().unwrap_or_else(|e| e.into_inner());
            if map.contains_key(client_id) {
                return;
            }
            map.insert(client_id.to_string(), now);
        }
        if announce {
            announce_connecting_flip_for(server, client_id);
        }
        let since = Arc::clone(&self.since);
        let srv_weak = Arc::downgrade(server);
        let cid = client_id.to_string();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                tokio::time::sleep(grace).await;
                let cleared = {
                    let mut map = since.lock().unwrap_or_else(|e| e.into_inner());
                    if map.get(&cid).copied() == Some(now) {
                        map.remove(&cid);
                        true
                    } else {
                        false
                    }
                };
                if cleared && let Some(srv) = srv_weak.upgrade() {
                    announce_connecting_flip_for(&srv, &cid);
                }
            });
        }
    }

    /// Clears `client_id`'s connecting mark (matching `expected_since` if
    /// provided) and announces the snapshot refresh.
    pub fn clear(&self, server: &TcpServer, client_id: &str, expected_since: Option<Instant>) {
        let cleared = {
            let mut map = self.since.lock().unwrap_or_else(|e| e.into_inner());
            match map.get(client_id).copied() {
                Some(at) if expected_since.is_none_or(|exp| exp == at) => {
                    map.remove(client_id);
                    true
                }
                _ => false,
            }
        };
        if cleared {
            announce_connecting_flip_for(server, client_id);
        }
    }

    /// Drops `client_id`'s mark silently without emitting a resync.
    pub fn forget(&self, client_id: &str) {
        self.since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
    }

    /// Reports whether `client_id` is currently marked connecting.
    #[must_use]
    pub fn is_connecting(&self, client_id: &str) -> bool {
        self.since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(client_id)
    }

    /// Handles an SFU peer state transition (`onPeerState` in `voice_connecting.go`).
    pub fn on_peer_state(&self, server: &Arc<TcpServer>, client_id: &str, connected: bool) {
        if connected {
            self.connected
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(client_id.to_string());
            self.clear(server, client_id, None);
            return;
        }
        self.connected
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
        if let Some(state) = server.deps.state.as_ref()
            && let Some(member) = state.get_client(client_id)
            && member.channel_id > 0
        {
            self.mark(server, client_id, true);
        }
    }

    /// Marks channel members currently connecting in `snapshot`
    /// (`decorateConnecting` in `voice_connecting.go`).
    pub fn decorate(&self, snapshot: &mut TreeSnapshot) {
        let map = self.since.lock().unwrap_or_else(|e| e.into_inner());
        if map.is_empty() {
            return;
        }
        fn walk(nodes: &mut [ChannelNode], map: &HashMap<String, Instant>) {
            for node in nodes {
                for member in &mut node.clients {
                    if member.channel_id > 0 && map.contains_key(&member.client_id) {
                        member.connecting = true;
                    }
                }
                walk(&mut node.children, map);
            }
        }
        walk(&mut snapshot.root_channels, &map);
    }
}

fn announce_connecting_flip_for(server: &TcpServer, client_id: &str) {
    let Some(bc) = server.deps.broadcast.as_ref() else {
        return;
    };
    if let Some(state) = server.deps.state.as_ref() {
        let Some(member) = state.get_client(client_id) else {
            return;
        };
        if state.presence_hidden(&member) {
            server.broadcast_to_admins(
                ROLE_RESYNC_DELIVERY,
                &serde_json::json!({}),
                &member.unique_id,
                None,
            );
            return;
        }
    }
    bc.broadcast_event(ROLE_RESYNC_DELIVERY, b"{}");
}

// --- Voice History & State Container ---

#[derive(Debug, Default)]
struct ClientVoiceHistory {
    epoch: u64,
    session_id: String,
    points: Vec<VoiceHistoryPoint>,
}

/// Runtime state shared across voice handlers, telemetry, diagnostics, and
/// per-packet authorization decisions.
#[derive(Default)]
pub struct VoiceState {
    pub publisher_guard_mu: Mutex<()>,
    pub connecting: VoiceConnecting,
    talk_decisions: Mutex<HashMap<String, Option<TalkDecision>>>,
    video_decisions: Mutex<HashMap<String, Option<TalkDecision>>>,
    last_position_at: Mutex<HashMap<String, Instant>>,
    voice_history: Mutex<HashMap<String, ClientVoiceHistory>>,
}

impl VoiceState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Removes per-client voice state on disconnect.
    pub fn remove_client(&self, client_id: &str) {
        self.connecting.forget(client_id);
        self.talk_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
        self.video_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
        self.last_position_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
        self.voice_history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(client_id);
    }

    /// Per-packet ingress pre-filter for microphone audio (`canTalk` in `voice.go`).
    #[must_use]
    pub fn can_talk(&self, server: &TcpServer, client_id: &str) -> bool {
        let Some(client) = server.client_by_id(client_id) else {
            return false;
        };
        if server.deps.authority.is_none() {
            return false;
        }
        let Some(state) = server.deps.state.as_ref() else {
            return false;
        };
        let Some(member) = state.get_client(client_id) else {
            return false;
        };
        if member.channel_id <= 0
            || member.server_muted
            || client.rules_blocked()
            || client.session_revoked()
        {
            return false;
        }
        let eval_res = server.try_role_evaluator();
        let (allowed, err) = match &eval_res {
            Ok(e) => (
                e.evaluate(client.user_id(), member.channel_id, &Capability::SPEAK)
                    .allowed,
                None,
            ),
            Err(err) => (false, Some(err)),
        };
        let mut map = self
            .talk_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_insert(None);
        resolve_talk(slot, member.channel_id, allowed, err)
    }

    /// Per-packet ingress pre-filter for video tracks (`canPublishVideo` in `voice.go`).
    #[must_use]
    pub fn can_publish_video(&self, server: &TcpServer, client_id: &str) -> bool {
        let Some(client) = server.client_by_id(client_id) else {
            return false;
        };
        if server.deps.authority.is_none() {
            return false;
        }
        let Some(state) = server.deps.state.as_ref() else {
            return false;
        };
        let Some((channel_id, _)) = state.client_channel_state(client_id) else {
            return false;
        };
        if channel_id <= 0 || client.rules_blocked() || client.session_revoked() {
            return false;
        }
        let eval_res = server.try_role_evaluator();
        let (allowed, err) = match &eval_res {
            Ok(e) => (
                e.evaluate(client.user_id(), channel_id, &Capability::SHARE_CAMERA)
                    .allowed
                    || e.evaluate(client.user_id(), channel_id, &Capability::SHARE_SCREEN)
                        .allowed,
                None,
            ),
            Err(err) => (false, Some(err)),
        };
        let mut map = self
            .video_decisions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let slot = map.entry(client_id.to_string()).or_insert(None);
        resolve_talk(slot, channel_id, allowed, err)
    }

    /// Router VAD callback updating state and emitting `speaking_changed` plus
    /// directed `whisper` events (`onSpeakingChanged` in `voice.go`).
    pub fn on_speaking_changed(
        &self,
        server: &TcpServer,
        voice: Option<&dyn MediaVoiceBackend>,
        client_id: &str,
        speaking: bool,
    ) {
        let Some(state) = server.deps.state.as_ref() else {
            return;
        };
        state.set_speaking(client_id, speaking);
        let Some(member) = state.get_client(client_id) else {
            return;
        };
        let speaking = member.is_speaking;
        let targets = voice
            .map(|v| v.whisper_targets(client_id))
            .unwrap_or_default();
        server.broadcast_event(
            EVENT_SPEAKING_CHANGED,
            &SpeakingEvent {
                client_id: client_id.to_string(),
                channel_id: member.channel_id,
                speaking,
                whisper: !targets.is_empty(),
            },
        );
        if targets.is_empty() {
            return;
        }
        let Some(bc) = server.deps.broadcast.as_ref() else {
            return;
        };
        let (from_unique_id, from_nickname) = server
            .client_by_id(client_id)
            .map(|c| (c.unique_id(), c.nickname()))
            .unwrap_or_default();
        let ev = WhisperEvent {
            channel_id: member.channel_id,
            from_client_id: client_id.to_string(),
            from_unique_id,
            from_nickname,
            speaking,
        };
        let Ok(payload) = event_envelope(EVENT_WHISPER, &ev) else {
            return;
        };
        for target in targets {
            if target == client_id {
                continue;
            }
            let _ = bc.broadcast_to_client(&target, &payload);
        }
    }

    fn allow_position(&self, client_id: &str, now: Instant) -> bool {
        let mut map = self
            .last_position_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if map
            .get(client_id)
            .is_some_and(|&prev| now.saturating_duration_since(prev) < POSITION_UPDATE_MIN_INTERVAL)
        {
            return false;
        }
        map.insert(client_id.to_string(), now);
        true
    }

    /// Appends one summarized telemetry point to the client's bounded history
    /// (at most 60 samples and 5 minutes) (`retainVoiceHistory` in
    /// `voice_diagnostics.go`).
    pub fn retain_voice_history(
        &self,
        client_id: &str,
        report: &VoiceTelemetry,
        epoch: u64,
        now: SystemTime,
    ) {
        let now_ms = system_time_millis(now);
        let mut point = VoiceHistoryPoint {
            observed_at: now_ms,
            track_count: report.tracks.len() as i64,
            rtt_ms: report.rtt_ms,
            output_state: report.output_state.clone(),
            ..Default::default()
        };
        let take_max = |cur: &mut Option<f64>, val: Option<f64>| {
            if let Some(v) = val
                && cur.is_none_or(|c| v > c)
            {
                *cur = Some(v);
            }
        };
        for track in &report.tracks {
            take_max(&mut point.loss_percent, track.loss_percent);
            take_max(&mut point.discard_percent, track.discard_percent);
            take_max(
                &mut point.concealment_percent,
                track.non_silent_concealment_percent,
            );
            take_max(&mut point.buffer_ms, track.buffer_ms);
        }

        let mut map = self.voice_history.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(client_id.to_string()).or_default();
        if entry.epoch != epoch || entry.session_id != report.session_id {
            entry.points.clear();
        }
        entry.epoch = epoch;
        entry.session_id = report.session_id.clone();
        entry
            .points
            .retain(|p| now_ms.saturating_sub(p.observed_at) <= VOICE_HISTORY_WINDOW_MS);
        if entry.points.len() >= MAX_VOICE_HISTORY_POINTS {
            let drop_n = entry.points.len() - (MAX_VOICE_HISTORY_POINTS - 1);
            entry.points.drain(..drop_n);
        }
        entry.points.push(point);
    }

    /// Builds a correlated [`VoiceDiagnostics`] snapshot for `client`
    /// (`voiceDiagnostics` in `voice_diagnostics.go`).
    #[must_use]
    pub fn voice_diagnostics(
        &self,
        server: &TcpServer,
        voice: Option<&dyn MediaVoiceBackend>,
        client: &Client,
    ) -> Option<VoiceDiagnostics> {
        let state = server.deps.state.as_ref()?;
        if !client.is_authed() {
            return None;
        }
        let cid = client.id();
        let member = state.get_client(&cid)?;
        let now = SystemTime::now();
        let now_ms = system_time_millis(now);
        let sample = client.overview_sample();
        let ping_ms = if sample.rtt_known {
            sample.rtt_ns / 1_000_000
        } else {
            -1
        };
        let mut result = VoiceDiagnostics {
            client_version: client.client_version(),
            server_version: server.server_short_version(),
            observed_at: now_ms,
            client_id: cid.clone(),
            nickname: member.nickname,
            channel_id: member.channel_id,
            ping_ms,
            client_report: None,
            transport: None,
            history: Vec::new(),
            paths: Vec::new(),
        };
        if let (Some(report), Some(received_at)) =
            (sample.voice_telemetry, sample.voice_telemetry_at)
            && report.channel_id == member.channel_id
            && sample.voice_telemetry_epoch == member.channel_epoch
        {
            let age = now
                .duration_since(received_at)
                .unwrap_or(Duration::ZERO)
                .as_millis() as i64;
            result.client_report = Some(VoiceClientReport {
                received_at: system_time_millis(received_at),
                age_ms: age,
                stale: age > VOICE_REPORT_STALE_MS,
                report,
            });
            if let Some(hist) = self
                .voice_history
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&cid)
                && hist.epoch == member.channel_epoch
            {
                result.history = hist
                    .points
                    .iter()
                    .filter(|p| now_ms.saturating_sub(p.observed_at) <= VOICE_HISTORY_WINDOW_MS)
                    .cloned()
                    .collect();
            }
        }
        if let Some(v) = voice {
            result.transport = v.voice_diagnostics(&cid);
        }
        correlate_voice_diagnostics(server, &mut result);
        Some(result)
    }
}

fn system_time_millis(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as i64
}

/// Correlates one voice media path against receiver track stats and publisher
/// sender stats (`correlateVoicePath` in `voice_diagnostics.go`).
#[must_use]
pub fn correlate_voice_path(
    receiver: Option<&VoiceReceiverDiagnostics>,
    receiver_at: i64,
    path: &VoiceMediaPath,
    publisher: Option<&VoiceClientReport>,
) -> VoiceCorrelatedPath {
    let mut result = VoiceCorrelatedPath {
        publisher_id: path.publisher_id.clone(),
        slot: path.slot.clone(),
        output_ssrc: path.output_ssrc,
        ingress: path.ingress.clone(),
        sender: None,
        sender_age_ms: None,
        receiver: None,
        feedback: None,
    };
    if let (Some(recv), Some(ingress)) = (receiver, path.ingress.as_ref())
        && recv.ssrc == Some(path.output_ssrc)
        && receiver_at >= ingress.started_at
    {
        result.receiver = Some(recv.clone());
    }
    let Some(ingress) = path.ingress.as_ref() else {
        return result;
    };
    if ingress.stale {
        return result;
    }
    let Some(pub_report) = publisher else {
        return result;
    };
    if pub_report.stale || pub_report.received_at < ingress.started_at {
        return result;
    }
    for sender in &pub_report.report.senders {
        if sender.ssrc == ingress.ssrc {
            result.sender = Some(sender.clone());
            result.sender_age_ms = Some(pub_report.age_ms);
            break;
        }
    }
    result
}

fn correlate_voice_diagnostics(server: &TcpServer, result: &mut VoiceDiagnostics) {
    let Some(transport) = result.transport.as_ref() else {
        return;
    };
    let state = server.deps.state.as_ref();
    let now = SystemTime::now();
    let mut paths = Vec::with_capacity(transport.paths.len());
    for path in &transport.paths {
        let mut receiver: Option<&VoiceReceiverDiagnostics> = None;
        let mut receiver_at = 0i64;
        if let Some(cr) = result.client_report.as_ref()
            && !cr.stale
        {
            receiver_at = cr.received_at;
            receiver = cr
                .report
                .tracks
                .iter()
                .find(|t| t.ssrc == Some(path.output_ssrc));
        }
        let publisher_report = server
            .client_by_id(&path.publisher_id)
            .zip(state.and_then(|s| s.get_client(&path.publisher_id)))
            .and_then(|(pub_client, member)| {
                let sample = pub_client.overview_sample();
                let report = sample.voice_telemetry?;
                let at = sample.voice_telemetry_at?;
                if sample.voice_telemetry_epoch != member.channel_epoch
                    || report.channel_id != member.channel_id
                {
                    return None;
                }
                let age = now.duration_since(at).unwrap_or(Duration::ZERO).as_millis() as i64;
                Some(VoiceClientReport {
                    received_at: system_time_millis(at),
                    age_ms: age,
                    stale: age > VOICE_REPORT_STALE_MS,
                    report,
                })
            });
        let mut correlated =
            correlate_voice_path(receiver, receiver_at, path, publisher_report.as_ref());
        if let Some(fb) = transport
            .receiver_reports
            .iter()
            .find(|r| r.ssrc == path.output_ssrc && !r.stale)
        {
            correlated.feedback = Some(fb.clone());
        }
        paths.push(correlated);
    }
    result.paths = paths;
}

/// Evaluates an HTTP GET request for `/debug/voice`
/// (`VoiceDiagnosticsHandler` in `voice_diagnostics.go`).
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn handle_voice_diagnostics_http(
    server: &TcpServer,
    voice_state: &VoiceState,
    voice: Option<&dyn MediaVoiceBackend>,
    remote_ip: IpAddr,
    method: &str,
    client_id_filter: &str,
    nickname_filter: &str,
    headers: &HashMap<String, String>,
) -> DiagnosticHttpResponse {
    if !is_direct_loopback(remote_ip, headers) {
        return DiagnosticHttpResponse::error(403, "local operator only");
    }
    if method != "GET" {
        return DiagnosticHttpResponse::method_not_allowed("GET");
    }
    let has_ctrl = |s: &str| s.chars().any(|c| matches!(c, '\0' | '\r' | '\n' | '\t'));
    if client_id_filter.len() > 80
        || nickname_filter.len() > 128
        || has_ctrl(client_id_filter)
        || has_ctrl(nickname_filter)
        || (!client_id_filter.is_empty() && !nickname_filter.is_empty())
    {
        return DiagnosticHttpResponse::error(400, "invalid diagnostic filter");
    }
    let clients: Vec<Arc<Client>> = if !client_id_filter.is_empty() {
        server.client_by_id(client_id_filter).into_iter().collect()
    } else {
        let mut list: Vec<Arc<Client>> = server
            .all_clients()
            .into_iter()
            .filter(|c| c.is_authed())
            .collect();
        list.sort_by_key(|c| c.id());
        list
    };

    let mut results = Vec::new();
    let mut truncated = false;
    for client in clients {
        let Some(diag) = voice_state.voice_diagnostics(server, voice, &client) else {
            continue;
        };
        if !nickname_filter.is_empty()
            && !crate::stream_diagnostics::unicode_case_eq(&diag.nickname, nickname_filter)
        {
            continue;
        }
        if results.len() == MAX_VOICE_DIAGNOSTICS_CLIENTS {
            truncated = true;
            break;
        }
        results.push(diag);
    }
    if (!client_id_filter.is_empty() || !nickname_filter.is_empty()) && results.is_empty() {
        return DiagnosticHttpResponse::error(404, "client not found");
    }

    // Encode each `VoiceDiagnostics` using its canonical wire JSON encoder.
    let mut items = Vec::with_capacity(results.len());
    for diag in &results {
        let mut raw = Vec::new();
        if diag.wire_encode(&mut raw).is_ok()
            && let Ok(val) = serde_json::from_slice::<serde_json::Value>(&raw)
        {
            items.push(val);
        }
    }
    match serde_json::to_vec(&serde_json::json!({
        "clients": items,
        "truncated": truncated,
    })) {
        Ok(body) => DiagnosticHttpResponse::json_bytes(body),
        Err(_) => DiagnosticHttpResponse::error(503, "voice diagnostics unavailable"),
    }
}

// --- Signaling & Control Handlers ---

/// Handles `MsgWebRTCOffer` (browser and native peer) (`handleWebRTCOffer` in
/// `voice.go` and `handleNativeOffer` in `native_peer.go`).
#[allow(clippy::too_many_arguments)]
pub async fn handle_webrtc_offer(
    server: &Arc<TcpServer>,
    voice: Option<&Arc<dyn MediaVoiceBackend>>,
    voice_state: &VoiceState,
    e2ee: &MediaE2eeConfig,
    seats: &MediaSeats,
    client: &Arc<Client>,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: WebRTCOffer = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed webrtc_offer: {err}"),
                )
                .await;
        }
    };
    let Some(voice) = voice else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "voice backend unavailable",
            )
            .await;
    };
    if !msg.peer.is_empty() {
        return handle_native_offer(server, voice, e2ee, client, origin, msg).await;
    }
    if let Some(reason) = e2ee.offer_rejection(server, client, &msg) {
        return server
            .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &reason)
            .await;
    }

    enum OfferOutcome {
        Answer {
            sdp: String,
            undo: crate::media_e2ee::SeatUndo,
        },
        Error {
            code: u16,
            message: String,
        },
        PeerReset,
    }

    let Some(outcome) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::CONNECT,
        true,
        false,
        |evaluator, channel_id| async move {
            if let Some(reason) = e2ee.offer_rejection(server, client, &msg) {
                return Ok(OfferOutcome::Error {
                    code: ERR_CODE_PERMISSION_DENIED,
                    message: reason,
                });
            }
            let Some(undo) =
                seats.take_media_seat(e2ee, server, Some(voice.as_ref()), client, channel_id)
            else {
                return Ok(OfferOutcome::Error {
                    code: ERR_CODE_PERMISSION_DENIED,
                    message: MediaE2eeChannelFull.to_string(),
                });
            };
            if let Some(ref eval) = evaluator {
                refresh_role_publishers(
                    server,
                    voice.as_ref(),
                    &voice_state.publisher_guard_mu,
                    eval,
                );
            }
            match apply_webrtc_offer_locked(server, voice.as_ref(), client, &msg) {
                Ok(sdp) => Ok(OfferOutcome::Answer { sdp, undo }),
                Err(VoiceBackendError::OfferCollision) => {
                    undo.undo();
                    Ok(OfferOutcome::Error {
                        code: ERR_CODE_UNAVAILABLE,
                        message: PeerError::OfferCollision.to_string(),
                    })
                }
                Err(VoiceBackendError::PeerReset) => {
                    undo.undo();
                    tracing::warn!(client_id = %client.id(), "webrtc offer failed with peer reset");
                    Ok(OfferOutcome::PeerReset)
                }
                Err(err) => {
                    undo.undo();
                    tracing::warn!(client_id = %client.id(), error = %err, "webrtc offer failed");
                    Ok(OfferOutcome::Error {
                        code: ERR_CODE_UNAVAILABLE,
                        message: "webrtc offer failed".to_string(),
                    })
                }
            }
        },
    )
    .await?
    else {
        return Ok(());
    };

    match outcome {
        OfferOutcome::Answer { sdp, undo } => {
            let res = server
                .write_message(
                    client,
                    MSG_WEBRTC_ANSWER,
                    &WebRTCAnswer {
                        sdp,
                        peer: String::new(),
                    },
                )
                .await;
            if res.is_err() {
                undo.undo();
                return res;
            }
            e2ee.announce_media_device(server, client);
            Ok(())
        }
        OfferOutcome::Error { code, message } => {
            server.send_error_for(client, origin, code, &message).await
        }
        OfferOutcome::PeerReset => Err(DispatchError::Protocol(
            PeerError::PeerReset(String::new()).to_string(),
        )),
    }
}

fn apply_webrtc_offer_locked(
    server: &Arc<TcpServer>,
    voice: &dyn MediaVoiceBackend,
    client: &Arc<Client>,
    msg: &WebRTCOffer,
) -> Result<String, VoiceBackendError> {
    let cid = client.id();
    let mut slots = HashMap::with_capacity(msg.tracks.len());
    for t in &msg.tracks {
        if !t.track_id.is_empty() {
            slots.insert(t.track_id.clone(), t.slot.clone());
        }
    }
    voice.declare_track_slots(&cid, &slots);

    let on_candidate = make_ice_candidate_callback(server, client, "");
    let offer_res = voice.handle_offer(&cid, &msg.sdp, Some(on_candidate));

    // Reconcile sharing state even after a failed rebuild.
    let sharing = voice
        .video_publications(&cid)
        .iter()
        .any(|s| s.publisher_id == cid && s.slot == SLOT_SCREEN);
    if let Some(state) = server.deps.state.as_ref() {
        state.set_sharing(&cid, sharing);
    }

    offer_res
}

async fn handle_native_offer(
    server: &Arc<TcpServer>,
    voice: &Arc<dyn MediaVoiceBackend>,
    e2ee: &MediaE2eeConfig,
    client: &Arc<Client>,
    origin: MessageType,
    msg: WebRTCOffer,
) -> Result<(), DispatchError> {
    if !voice.supports_native_peer() || msg.peer != PEER_NATIVE {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "webrtc_offer for an unknown peer",
            )
            .await;
    }
    let cid = client.id();
    if msg.sdp.is_empty() {
        let _ = voice.close_native_peer(&cid);
        return Ok(());
    }
    if let Some(reason) = e2ee.offer_rejection(server, client, &msg) {
        return server
            .send_error_for(client, origin, ERR_CODE_PERMISSION_DENIED, &reason)
            .await;
    }

    enum NativeOfferOutcome {
        Answer(String),
        Error { code: u16, message: String },
    }

    let Some(outcome) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::SHARE_SCREEN,
        true,
        false,
        |_eval, _channel_id| async move {
            if let Some(reason) = e2ee.offer_rejection(server, client, &msg) {
                return Ok(NativeOfferOutcome::Error {
                    code: ERR_CODE_PERMISSION_DENIED,
                    message: reason,
                });
            }
            let mut slots = HashMap::with_capacity(msg.tracks.len());
            for t in &msg.tracks {
                if !t.track_id.is_empty() {
                    slots.insert(t.track_id.clone(), t.slot.clone());
                }
            }
            let on_candidate = make_ice_candidate_callback(server, client, PEER_NATIVE);
            match voice.handle_native_offer(&cid, &msg.sdp, &slots, Some(on_candidate)) {
                Ok(answer) => Ok(NativeOfferOutcome::Answer(answer)),
                Err(VoiceBackendError::NativeSlot(err_msg)) => Ok(NativeOfferOutcome::Error {
                    code: ERR_CODE_MALFORMED,
                    message: err_msg,
                }),
                Err(VoiceBackendError::NoPeer) => Ok(NativeOfferOutcome::Error {
                    code: ERR_CODE_UNAVAILABLE,
                    message: "the native media peer needs an established voice session".to_string(),
                }),
                Err(err) => {
                    if matches!(err, VoiceBackendError::PeerReset) {
                        let _ = voice.close_native_peer(&cid);
                    }
                    tracing::warn!(client_id = %cid, error = %err, "native webrtc offer failed");
                    Ok(NativeOfferOutcome::Error {
                        code: ERR_CODE_UNAVAILABLE,
                        message: "native webrtc offer failed".to_string(),
                    })
                }
            }
        },
    )
    .await?
    else {
        return Ok(());
    };

    match outcome {
        NativeOfferOutcome::Answer(answer) => {
            server
                .write_message(
                    client,
                    MSG_WEBRTC_ANSWER,
                    &WebRTCAnswer {
                        sdp: answer,
                        peer: PEER_NATIVE.to_string(),
                    },
                )
                .await
        }
        NativeOfferOutcome::Error { code, message } => {
            server.send_error_for(client, origin, code, &message).await
        }
    }
}

fn make_ice_candidate_callback(
    server: &Arc<TcpServer>,
    client: &Arc<Client>,
    peer_label: &'static str,
) -> LocalCandidateCallback {
    let srv_weak = Arc::downgrade(server);
    let client_weak = Arc::downgrade(client);
    let rt_handle = tokio::runtime::Handle::try_current().ok();
    Arc::new(move |candidate: &str, sdp_mid: &str, mline_index: u16| {
        let (Some(srv), Some(c), Some(handle)) = (
            srv_weak.upgrade(),
            client_weak.upgrade(),
            rt_handle.as_ref(),
        ) else {
            return;
        };
        let msg = IceCandidate {
            candidate: candidate.to_string(),
            sdp_mid: sdp_mid.to_string(),
            sdp_mline_index: mline_index,
            peer: peer_label.to_string(),
        };
        handle.spawn(async move {
            let _ = write_voice_signal(&srv, &c, MSG_ICE_CANDIDATE, &msg).await;
        });
    })
}

/// Handles `MsgWebRTCAnswer` (`handleWebRTCAnswer` in `voice.go`).
pub async fn handle_webrtc_answer(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: WebRTCAnswer = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed webrtc_answer: {err}"),
                )
                .await;
        }
    };
    let Some(voice) = voice else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "voice backend unavailable",
            )
            .await;
    };
    if !msg.peer.is_empty() {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "webrtc_answer for an unknown peer",
            )
            .await;
    }
    let Some(answer_ok) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::CONNECT,
        true,
        true,
        |_eval, _ch| async move { Ok(voice.handle_answer(&client.id(), &msg.sdp).is_ok()) },
    )
    .await?
    else {
        return Ok(());
    };
    if !answer_ok {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_NOT_FOUND,
                "webrtc answer failed: no active session",
            )
            .await;
    }
    Ok(())
}

/// Handles `MsgICECandidate` (`handleICECandidate` in `voice.go`).
pub async fn handle_ice_candidate(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: IceCandidate = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed ice_candidate: {err}"),
                )
                .await;
        }
    };
    let Some(voice) = voice else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "voice backend unavailable",
            )
            .await;
    };
    let peer_id = if msg.peer == PEER_NATIVE && voice.supports_native_peer() {
        native_peer_id(&client.id())
    } else if !msg.peer.is_empty() {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "ice_candidate for an unknown peer",
            )
            .await;
    } else {
        client.id()
    };

    with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::CONNECT,
        true,
        true,
        |_eval, _ch| async move {
            if let Err(err) =
                voice.add_ice_candidate(&peer_id, &msg.candidate, &msg.sdp_mid, msg.sdp_mline_index)
            {
                tracing::debug!(client_id = %client.id(), error = %err, "ice candidate rejected");
            }
            Ok(())
        },
    )
    .await
}

/// Handles `MsgWhisperSet` (`handleWhisperSet` in `voice.go` + `roleWhisperSet`
/// in `role_media_controls.go`).
pub async fn handle_whisper_set(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    voice_state: &VoiceState,
    e2ee: &MediaE2eeConfig,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: WhisperSet = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed whisper_set: {err}"),
                )
                .await;
        }
    };
    if msg.unique_ids.len() > MAX_WHISPER_TARGETS || msg.channel_ids.len() > MAX_WHISPER_TARGETS {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "too many whisper targets",
            )
            .await;
    }
    let Some(voice) = voice else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "voice backend unavailable",
            )
            .await;
    };
    if msg.active && e2ee.required() {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_PERMISSION_DENIED,
                &media_e2ee_error(
                    MEDIA_E2EE_REASON_WHISPER,
                    "whisper is unavailable while channel media is end-to-end encrypted",
                ),
            )
            .await;
    }

    let ack_requested = msg.ack_requested;
    let active = msg.active;
    let unique_ids = msg.unique_ids.clone();
    let channel_ids = msg.channel_ids.clone();
    let Some(outcome) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::WHISPER,
        msg.active,
        false,
        |evaluator, source_channel| async move {
            if let Some(ref eval) = evaluator {
                refresh_role_publishers(server, voice, &voice_state.publisher_guard_mu, eval);
            }
            if !msg.active {
                voice.set_whisper(&client.id(), &[], &[], false);
                return Ok(Ok(()));
            }
            let Some(state) = server.deps.state.as_ref() else {
                return Ok(Err(AuthzError::Unavailable(None)));
            };
            let all_clients = server.all_clients();
            let mut client_ids = Vec::with_capacity(msg.unique_ids.len());
            for uid in &msg.unique_ids {
                let mut picked: Option<Arc<Client>> = None;
                for target in &all_clients {
                    if !target.is_authed() || target.unique_id() != *uid || target.rules_blocked() {
                        continue;
                    }
                    if let Some(ref eval) = evaluator
                        && !server.role_poke_target_visible(eval, client, &target.id())
                    {
                        continue;
                    }
                    let Some((dest, _)) = state.client_channel_state(&target.id()) else {
                        continue;
                    };
                    if dest <= 0 {
                        continue;
                    }
                    if let Some(ref eval) = evaluator {
                        let can_whisper_dest = eval
                            .evaluate(client.user_id(), dest, &Capability::WHISPER)
                            .allowed;
                        let target_connect = eval
                            .evaluate(target.user_id(), dest, &Capability::CONNECT)
                            .allowed;
                        let target_view_src = eval
                            .evaluate(target.user_id(), source_channel, &Capability::VIEW_CHANNEL)
                            .allowed;
                        if !can_whisper_dest || !target_connect || !target_view_src {
                            continue;
                        }
                    }
                    picked = Some(Arc::clone(target));
                    break;
                }
                let Some(target) = picked else {
                    return Ok(Err(AuthzError::RoleForbidden));
                };
                client_ids.push(target.id());
            }
            for &dest in &msg.channel_ids {
                if dest <= 0 || state.get_channel(dest).is_none() {
                    return Ok(Err(AuthzError::RoleForbidden));
                }
                if let Some(ref eval) = evaluator
                    && !eval
                        .evaluate(client.user_id(), dest, &Capability::WHISPER)
                        .allowed
                {
                    return Ok(Err(AuthzError::RoleForbidden));
                }
            }
            let cid_refs: Vec<&str> = client_ids.iter().map(String::as_str).collect();
            voice.set_whisper(&client.id(), &cid_refs, &msg.channel_ids, true);
            Ok(Ok(()))
        },
    )
    .await?
    else {
        return Ok(());
    };
    match outcome {
        Ok(()) => {
            acknowledge_media_control(
                server,
                client,
                ack_requested,
                MediaControlSaved {
                    operation: MSG_WHISPER_SET,
                    active,
                    unique_ids,
                    channel_ids,
                    ..Default::default()
                },
            )
            .await
        }
        Err(err) => server.send_role_error(client, origin, err).await,
    }
}

/// Handles `MsgPositionUpdate` (`handlePositionUpdate` in `voice.go` +
/// `rolePositionUpdate` in `role_media_controls.go`).
pub async fn handle_position_update(
    server: &TcpServer,
    voice_state: &VoiceState,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: PositionUpdate = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed position_update: {err}"),
                )
                .await;
        }
    };
    if server.deps.state.is_none() || server.deps.broadcast.is_none() {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "state backend unavailable",
            )
            .await;
    }
    if msg.channel_id <= 0 || !msg.valid_position() {
        return server
            .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid position")
            .await;
    }
    with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::CONNECT,
        true,
        true,
        |_eval, channel_id| async move {
            if msg.channel_id != channel_id {
                return Ok(());
            }
            if !voice_state.allow_position(&client.id(), Instant::now()) {
                return Ok(());
            }
            let payload = event_envelope(
                EVENT_POSITION,
                &PositionEvent {
                    context: msg.context,
                    channel_id,
                    client_id: client.id(),
                    x: msg.x,
                    y: msg.y,
                    z: msg.z,
                },
            )
            .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            if let Some(bc) = server.deps.broadcast.as_ref() {
                bc.broadcast_to_channel(channel_id, &payload);
            }
            Ok(())
        },
    )
    .await
}

/// Handles `MsgPrioritySpeaker` (`handlePrioritySpeaker` in `voice.go` +
/// `rolePrioritySpeaker` in `role_media_controls.go`).
pub async fn handle_priority_speaker(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: PrioritySpeaker = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed priority_speaker: {err}"),
                )
                .await;
        }
    };
    if server.deps.state.is_none() || server.deps.broadcast.is_none() {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "state backend unavailable",
            )
            .await;
    }
    let Some(()) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::PRIORITY_SPEAKER,
        msg.active,
        false,
        |_eval, channel_id| async move {
            if let Some(state) = server.deps.state.as_ref() {
                state.set_priority_speaker(&client.id(), msg.active);
            }
            server.broadcast_event(
                EVENT_PRIORITY_SPEAKER_CHANGED,
                &PrioritySpeakerEvent {
                    client_id: client.id(),
                    channel_id,
                    active: msg.active,
                },
            );
            Ok(())
        },
    )
    .await?
    else {
        return Ok(());
    };
    acknowledge_media_control(
        server,
        client,
        msg.ack_requested,
        MediaControlSaved {
            operation: MSG_PRIORITY_SPEAKER,
            active: msg.active,
            ..Default::default()
        },
    )
    .await
}

/// Handles `MsgScreenShare` (`roleScreenShare` in `role_media_controls.go`).
pub async fn handle_screen_share(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: ScreenShare = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed screen_share: {err}"),
                )
                .await;
        }
    };
    if server.deps.state.is_none() || server.deps.broadcast.is_none() {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "state backend unavailable",
            )
            .await;
    }
    let Some(()) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::SHARE_SCREEN,
        msg.active,
        false,
        |_eval, channel_id| async move {
            if let Some(state) = server.deps.state.as_ref() {
                state.set_sharing(&client.id(), msg.active);
            }
            let payload = event_envelope(
                EVENT_SCREENSHARE_CHANGED,
                &ScreenshareEvent {
                    client_id: client.id(),
                    channel_id,
                    active: msg.active,
                    max_height: msg.max_height,
                },
            )
            .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            if let Some(bc) = server.deps.broadcast.as_ref() {
                bc.broadcast_to_channel(channel_id, &payload);
            }
            Ok(())
        },
    )
    .await?
    else {
        return Ok(());
    };
    acknowledge_media_control(
        server,
        client,
        msg.ack_requested,
        MediaControlSaved {
            operation: MSG_SCREEN_SHARE,
            active: msg.active,
            max_height: msg.max_height,
            ..Default::default()
        },
    )
    .await
}

/// Handles `MsgVideoQuality` (`handleVideoQuality` in `voice.go`).
pub async fn handle_video_quality(
    server: &TcpServer,
    voice: Option<&dyn MediaVoiceBackend>,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: VideoQuality = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed video_quality: {err}"),
                )
                .await;
        }
    };
    let Some(voice) = voice else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "voice backend unavailable",
            )
            .await;
    };
    let ack_requested = msg.ack_requested;
    let saved = MediaControlSaved {
        operation: MSG_VIDEO_QUALITY,
        quality: msg.quality.clone(),
        publisher_id: msg.publisher_id.clone(),
        slot: msg.slot.clone(),
        generation: msg.generation,
        session: msg.session,
        ..Default::default()
    };
    let Some(res) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::CONNECT,
        true,
        true,
        |_eval, _ch| async move {
            let res = if !msg.publisher_id.is_empty()
                || !msg.slot.is_empty()
                || msg.generation != 0
                || msg.session != 0
            {
                voice.set_stream_video_quality(
                    &client.id(),
                    &msg.publisher_id,
                    &msg.slot,
                    msg.generation,
                    msg.session,
                    &msg.quality,
                )
            } else {
                voice.set_video_quality(&client.id(), &msg.quality)
            };
            Ok(res)
        },
    )
    .await?
    else {
        return Ok(());
    };
    if let Err(err) = res {
        return server
            .send_error_for(client, origin, ERR_CODE_MALFORMED, &err)
            .await;
    }
    acknowledge_media_control(server, client, ack_requested, saved).await
}

/// Handles `MsgRecordingControl` (`handleRecordingControl` in `voice.go` +
/// `recording_notice.go`).
#[allow(clippy::too_many_arguments)]
pub async fn handle_recording_control(
    server: &Arc<TcpServer>,
    voice_available: bool,
    recorder: Option<&Arc<dyn MediaRecorderBackend>>,
    channel_lifecycle: Option<&Arc<dyn ChannelLifecycleBackend>>,
    recordings: &RecordingNoticeManager,
    e2ee: &MediaE2eeConfig,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: RecordingControl = match decode(Some(frame)) {
        Ok(m) => m,
        Err(err) => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("malformed recording_control: {err}"),
                )
                .await;
        }
    };
    let Some(recorder) = recorder else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "recording backend unavailable",
            )
            .await;
    };
    if !voice_available {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "recording backend unavailable",
            )
            .await;
    }

    let rec_guard = recordings.lock_handle().lock().await;
    let evaluator =
        match server.require_role_access(client, msg.channel_id, &Capability::RECORD_CHANNEL) {
            Ok(e) => e,
            Err(err) => {
                drop(rec_guard);
                return server.send_role_error(client, origin, err).await;
            }
        };
    if msg.channel_id <= 0 || client.user_id() <= 0 || client.rules_blocked() {
        drop(rec_guard);
        return server
            .send_role_error(client, origin, AuthzError::RoleForbidden)
            .await;
    }
    match msg.action.as_str() {
        "start" => {
            if e2ee.required() {
                drop(rec_guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        &media_e2ee_error(
                            MEDIA_E2EE_REASON_RECORDING,
                            "server recording is disabled because channel media is end-to-end encrypted",
                        ),
                    )
                    .await;
            }
            let started = if let Some(lc) = channel_lifecycle {
                let rec = Arc::clone(recorder);
                let ch = msg.channel_id;
                match lc
                    .with_channel_lifecycle(
                        ch,
                        Box::new(move || Box::pin(async move { rec.start(ch).await })),
                    )
                    .await
                {
                    Ok(s) => s,
                    Err(BackendError::NotFound) => {
                        let _ = recorder.stop(msg.channel_id);
                        drop(rec_guard);
                        return server
                            .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                            .await;
                    }
                    Err(_) => {
                        drop(rec_guard);
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "recording start failed",
                            )
                            .await;
                    }
                }
            } else if server.deps.channels.is_none() {
                drop(rec_guard);
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_UNAVAILABLE,
                        "channel backend unavailable",
                    )
                    .await;
            } else if server
                .deps
                .state
                .as_ref()
                .and_then(|s| s.get_channel(msg.channel_id))
                .is_none()
            {
                drop(rec_guard);
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "channel not found")
                    .await;
            } else {
                match recorder.start(msg.channel_id).await {
                    Ok(s) => {
                        if server
                            .deps
                            .state
                            .as_ref()
                            .and_then(|s| s.get_channel(msg.channel_id))
                            .is_none()
                        {
                            let _ = recorder.stop(msg.channel_id);
                            drop(rec_guard);
                            return server
                                .send_error_for(
                                    client,
                                    origin,
                                    ERR_CODE_NOT_FOUND,
                                    "channel not found",
                                )
                                .await;
                        }
                        s
                    }
                    Err(_) => {
                        drop(rec_guard);
                        return server
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_UNAVAILABLE,
                                "recording start failed",
                            )
                            .await;
                    }
                }
            };
            // Re-verify recording authorization and session validity after the
            // async recorder start finishes so a revocation racing start never
            // leaves an unauthorized recording running.
            if let Err(err) =
                server.require_role_access(client, msg.channel_id, &Capability::RECORD_CHANNEL)
            {
                let _ = recorder.stop(msg.channel_id);
                drop(rec_guard);
                return server.send_role_error(client, origin, err).await;
            }
            if client.rules_blocked() {
                let _ = recorder.stop(msg.channel_id);
                drop(rec_guard);
                return server
                    .send_role_error(client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            recordings
                .start_notice(server, msg.channel_id, client.unique_id(), started.done)
                .await;
            recordings.set_owner(msg.channel_id, client.user_id());
            tracing::info!(
                client_id = %client.id(),
                channel_id = msg.channel_id,
                output = %started.file_path,
                "recording started"
            );
            Ok(())
        }
        "stop" => {
            if let Some(owner) = recordings.owner(msg.channel_id)
                && owner != client.user_id()
                && !evaluator.can_manage_member(client.user_id(), owner)
            {
                drop(rec_guard);
                return server
                    .send_role_error(client, origin, AuthzError::RoleForbidden)
                    .await;
            }
            if recorder.stop(msg.channel_id).is_err() {
                drop(rec_guard);
                return server
                    .send_error_for(client, origin, ERR_CODE_NOT_FOUND, "recording stop failed")
                    .await;
            }
            recordings.set_stop_actor(msg.channel_id, client.unique_id());
            recordings.finish_notice(server, msg.channel_id, None).await;
            recordings.clear_owner(msg.channel_id);
            tracing::info!(
                client_id = %client.id(),
                channel_id = msg.channel_id,
                "recording stopped"
            );
            Ok(())
        }
        other => {
            drop(rec_guard);
            server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    &format!("unknown recording action: {other}"),
                )
                .await
        }
    }
}

/// Handles `MsgAudioStateSet` (`handleAudioStateSet` in `audio_state.go`).
pub async fn handle_audio_state_set(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let msg: AudioStateSet = match decode(Some(frame)) {
        Ok(m) => m,
        Err(_) => {
            return server
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "malformed audio state")
                .await;
        }
    };
    let Some(state) = server.deps.state.as_ref() else {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_UNAVAILABLE,
                "state backend unavailable",
            )
            .await;
    };
    let saved = {
        let _meta = server.role_metadata_mu.lock().await;
        let _action = client.lock_role_action().await;
        if server.deps.authority.is_some()
            && let Err(err) = server.require_role_session(client)
        {
            drop(_action);
            drop(_meta);
            return server.send_role_error(client, origin, err).await;
        }
        let muted = msg.muted || msg.deafened;
        let (changed, ok) = state.set_audio_state(&client.id(), muted, msg.deafened);
        if !ok {
            drop(_action);
            drop(_meta);
            return server
                .send_metadata_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "session unavailable",
                )
                .await;
        }
        let saved = AudioStateSaved {
            client_id: client.id(),
            muted,
            deafened: msg.deafened,
        };
        if changed {
            server.broadcast_event(
                EVENT_AUDIO_STATE_CHANGED,
                &serde_json::json!({
                    "client_id": saved.client_id,
                    "muted": saved.muted,
                    "deafened": saved.deafened,
                }),
            );
        }
        saved
    };
    server
        .write_metadata_reply(client, MSG_AUDIO_STATE_SAVED, &saved)
        .await
}

/// Handles `MsgVoiceTelemetry` (`handleVoiceTelemetry` in `voice_diagnostics.go`).
pub async fn handle_voice_telemetry(
    server: &TcpServer,
    voice_state: &VoiceState,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let report: VoiceTelemetry = if frame.payload.len() > MAX_VOICE_TELEMETRY_BYTES {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_MALFORMED,
                "invalid voice diagnostics",
            )
            .await;
    } else {
        match decode::<VoiceTelemetry>(Some(frame)) {
            Ok(r) if r.valid() => r,
            _ => {
                return server
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_MALFORMED,
                        "invalid voice diagnostics",
                    )
                    .await;
            }
        }
    };

    let Some(channel_changed) = run_with_role_channel_lease(
        server,
        client,
        origin,
        &Capability::CONNECT,
        true,
        true,
        |_eval, channel_id| async move {
            if channel_id != report.channel_id {
                return Ok(true);
            }
            let Some(state) = server.deps.state.as_ref() else {
                return Ok(false);
            };
            let Some(member) = state.get_client(&client.id()) else {
                return Ok(false);
            };
            let sample = client.overview_sample();
            if sample.voice_telemetry_epoch == member.channel_epoch
                && sample
                    .voice_telemetry_mono
                    .is_some_and(|at| at.elapsed() < VOICE_TELEMETRY_MIN_INTERVAL)
            {
                return Ok(false);
            }
            let now = SystemTime::now();
            voice_state.retain_voice_history(&client.id(), &report, member.channel_epoch, now);
            client.set_voice_telemetry(report, member.channel_epoch, now);
            Ok(false)
        },
    )
    .await?
    else {
        return Ok(());
    };
    if channel_changed {
        return server
            .send_error_for(
                client,
                origin,
                ERR_CODE_CONFLICT,
                "voice diagnostics channel changed",
            )
            .await;
    }
    Ok(())
}

/// Handles `MsgVoiceQueueRequest` (`handleVoiceQueue` in `voice_queue.go`).
pub async fn handle_voice_queue(
    server: &TcpServer,
    client: &Client,
    origin: MessageType,
    frame: &Frame,
) -> Result<(), DispatchError> {
    let request: VoiceQueueRequest = match decode::<VoiceQueueRequest>(Some(frame)) {
        Ok(r)
            if r.channel_id > 0
                && matches!(r.action.as_str(), "raise" | "lower" | "next" | "clear") =>
        {
            r
        }
        _ => {
            return server
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "invalid voice queue action",
                )
                .await;
        }
    };
    let Some(state) = server.deps.state.as_ref() else {
        return server
            .send_error_for(client, origin, ERR_CODE_UNAVAILABLE, "state unavailable")
            .await;
    };
    enum QueueOutcome {
        Ok {
            result: VoiceQueueResult,
            moderating: bool,
            uid: String,
            target: String,
        },
        MetaErr(u16, &'static str),
    }

    let outcome = {
        let _meta = server.role_metadata_mu.lock().await;
        let evaluator = match server.require_role_session(client) {
            Ok(e) => e,
            Err(err) => {
                drop(_meta);
                return server.send_role_error(client, origin, err).await;
            }
        };
        let cid = client.id();
        let uid = client.unique_id();
        let Some(self_member) = state.get_client(&cid) else {
            return {
                drop(_meta);
                server
                    .send_metadata_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "join this voice channel first",
                    )
                    .await
            };
        };
        if self_member.channel_id != request.channel_id
            || !evaluator
                .evaluate(client.user_id(), request.channel_id, &Capability::CONNECT)
                .allowed
        {
            QueueOutcome::MetaErr(ERR_CODE_PERMISSION_DENIED, "join this voice channel first")
        } else {
            let target = if request.client_id.is_empty() {
                cid.clone()
            } else {
                request.client_id.clone()
            };
            let moderating = request.action == "next" || request.action == "clear" || target != cid;
            let can_mute = evaluator
                .evaluate(
                    client.user_id(),
                    request.channel_id,
                    &Capability::MUTE_MEMBERS,
                )
                .allowed;
            if (request.action == "raise" && target != cid) || (moderating && !can_mute) {
                QueueOutcome::MetaErr(
                    ERR_CODE_PERMISSION_DENIED,
                    "queue moderation requires Mute members",
                )
            } else {
                let can_view_conn = evaluator
                    .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed;
                let mut err_out: Option<QueueOutcome> = None;
                if target != cid && request.action == "lower" {
                    match state.get_client(&target) {
                        None => {
                            err_out = Some(QueueOutcome::MetaErr(
                                ERR_CODE_NOT_FOUND,
                                "member not found",
                            ));
                        }
                        Some(member)
                            if member.channel_id != request.channel_id
                                || (member.status == "invisible"
                                    && member.unique_id != uid
                                    && !can_view_conn) =>
                        {
                            err_out = Some(QueueOutcome::MetaErr(
                                ERR_CODE_NOT_FOUND,
                                "member not found",
                            ));
                        }
                        Some(_) => {}
                    }
                }
                if let Some(err) = err_out {
                    err
                } else {
                    let members = state.channel_members(request.channel_id);
                    let mut first_id = String::new();
                    let mut first_order = 0u64;
                    if request.action == "next" {
                        for member in &members {
                            if member.hand_raised_order > 0
                                && (first_order == 0 || member.hand_raised_order < first_order)
                            {
                                first_id = member.client_id.clone();
                                first_order = member.hand_raised_order;
                            }
                        }
                    }
                    let mut denied = false;
                    for member in &members {
                        if member.client_id == cid {
                            continue;
                        }
                        let affected = (request.action == "lower" && member.client_id == target)
                            || (request.action == "clear"
                                && (member.hand_raised_order > 0 || member.hand_called))
                            || (request.action == "next"
                                && !first_id.is_empty()
                                && (member.client_id == first_id || member.hand_called));
                        if affected
                            && (!evaluator.can_manage_member(client.user_id(), member.user_id)
                                || (member.status == "invisible"
                                    && member.unique_id != uid
                                    && !can_view_conn))
                        {
                            denied = true;
                            break;
                        }
                    }
                    if denied {
                        QueueOutcome::MetaErr(ERR_CODE_PERMISSION_DENIED, "queue moderation denied")
                    } else {
                        match state.update_voice_queue(request.channel_id, &target, &request.action)
                        {
                            Err(_) => QueueOutcome::MetaErr(
                                ERR_CODE_NOT_FOUND,
                                "voice queue member unavailable",
                            ),
                            Ok(mut chosen) => {
                                let after_members = state.channel_members(request.channel_id);
                                if !same_voice_queue(&members, &after_members, request.channel_id) {
                                    let actor_hidden = state
                                        .get_client(&cid)
                                        .is_some_and(|a| state.presence_hidden(&a));
                                    if actor_hidden && request.action != "clear" {
                                        server.broadcast_to_admins(
                                            EVENT_VOICE_QUEUE_CHANGED,
                                            &serde_json::json!({}),
                                            &uid,
                                            Some(&evaluator),
                                        );
                                    } else {
                                        server.broadcast_event(
                                            EVENT_VOICE_QUEUE_CHANGED,
                                            &serde_json::json!({}),
                                        );
                                    }
                                }
                                // A moderation acknowledgement must not disclose an invisible next speaker.
                                if request.action == "next" || request.action == "clear" {
                                    chosen.clear();
                                }
                                QueueOutcome::Ok {
                                    result: VoiceQueueResult {
                                        channel_id: request.channel_id,
                                        action: request.action.clone(),
                                        client_id: chosen,
                                    },
                                    moderating,
                                    uid,
                                    target,
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    match outcome {
        QueueOutcome::MetaErr(code, msg) => {
            server
                .send_metadata_error_for(client, origin, code, msg)
                .await
        }
        QueueOutcome::Ok {
            result,
            moderating,
            uid,
            target,
        } => {
            let reply_res = server
                .write_metadata_reply(client, MSG_VOICE_QUEUE_RESULT, &result)
                .await;
            if moderating && let Some(audit) = server.deps.audit.as_ref() {
                let detail = format!("action={}", request.action);
                let _ = tokio::time::timeout(
                    Duration::from_secs(5),
                    audit.audit_scoped(
                        &uid,
                        "voice_queue_moderated",
                        &target,
                        &detail,
                        &[request.channel_id],
                    ),
                )
                .await;
            }
            reply_res
        }
    }
}

/// Reports whether the voice queue state of `channel_id`'s members is identical
/// in `before` and `after` (`sameVoiceQueue` in `voice_queue.go`).
#[must_use]
pub fn same_voice_queue(before: &[StateClient], after: &[StateClient], channel_id: i64) -> bool {
    fn extract(list: &[StateClient], channel_id: i64) -> HashMap<&str, (u64, bool)> {
        list.iter()
            .filter(|m| m.channel_id == channel_id)
            .map(|m| (m.client_id.as_str(), (m.hand_raised_order, m.hand_called)))
            .collect()
    }
    extract(before, channel_id) == extract(after, channel_id)
}
