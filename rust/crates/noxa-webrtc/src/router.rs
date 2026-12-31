//! SFU media [`Router`] tying together channel membership, per-publisher/slot
//! output tracks, voice/video forwarding, VAD, echo & whisper isolation,
//! video watch consent, GOP caching, H.264/H.265/VP8 bounds & continuity,
//! adaptive reordering, keyframe PLI/FIR routing, and recorder taps
//! (`router.go`, `router_peers.go`, `router_slots.go`, `router_keyframe.go`,
//! `router_video_forward.go`, `router_video_read.go`, `router_voice_forward.go`,
//! `router_voice_path.go`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use noxa_gocompat_time::Time;
use noxa_keyframe::FeedbackGate;
use rtc::rtp_transceiver::RTCRtpSenderId;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::codec::{
    AudioContinuity, H264BoundsInspector, VideoBounds, VideoContinuity, Vp8BoundsInspector,
    admitted_h264_codec, admitted_h265_level, same_video_codec,
};
use crate::context_rwmutex::{CancelFlag, ContextWriteGuard, LockError};
use crate::diagnostics::{
    AudioIngressDiagnostic, KeyframeRequestOutcome, KeyframeRequestReason, ReadStageTracker,
    StreamTimingCoordinator, VideoIngressDiagnostic, diagnostic_video_rid,
};
use crate::h264_forward::H264ForwardFrame;
use crate::h265_forward::H265ForwardFrame;
use crate::media_delivery::{
    MediaCommit, MediaDelivery, MediaGuard, MediaWriteError, ScopedTrackWriter, TrackWriter,
    build_media_commit,
};
use crate::media_egress::{
    EgressScopeMode, MediaEgressRegistry, MediaEgressStream, MediaGuardFn, MediaTicket,
    PolicyCheckFn, PolicyCheckOutcome, ScopeCheckFn, WriteErrorKind,
};
use crate::media_pacer::{MediaPacer, PacedStreamConfig};
use crate::media_timing::SourceTimingTable;
use crate::opus::ChannelAudio;
use crate::peer::{
    ConnectionState, InboundRtcp, LocalTrack, MediaPolicy, PeerConnectionWrapper, RemoteTrack,
    SignalingState,
};
use crate::peer_video_repair_rtt::VideoRepairRttHandle;
use crate::rtp::{
    KEYFRAME_REQUEST_WINDOW, MILLISECOND, MIME_TYPE_H264, MIME_TYPE_H265, MIME_TYPE_OPUS,
    MIME_TYPE_VP8, ReceptionReport, RtpCodecCapability, RtpCodecParameters, RtpHeader, RtpPacket,
    SECOND, SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, SenderReport, is_video_padding,
    now_time,
};
use crate::scopes::{
    EchoScope, MediaScopeMode, WhisperConfig, WhisperScopeTable, gated_media_scope, sanitize_offer,
    unannounced_outputs, video_recording_consumer,
};
use crate::sdp_helpers::{
    PeerError, SLOT_SEP, default_slot, is_default_slot, native_slot, slot_diff, slot_is_video,
    slot_stream_id, slot_track_id,
};
use crate::video_gop_cache::{
    GopBackfillQueue, GopCache, GopRefillTracker, gop_cacheable, inject_gop,
};
use crate::video_ingress_dispatch::VideoIngressDispatch;
use crate::video_limits::{VideoLimitsState, VideoPolicySnapshot};
use crate::video_preview::{VideoPreviewCache, VideoPreviewError};
use crate::video_reorder::{VIDEO_REPAIR_POLL, VideoReorder, adaptive_video_repair_wait};
use crate::video_startup::{ReceiverRecoveryError, clamp_startup_demand};
use crate::video_watch::{
    PublisherAccess, StartupOutputState, VideoPublication, VideoWatchError, VideoWatchManager,
    VideoWatchPairs, layer_fallback, quality_to_rid, watch_slot,
};

mod operator;

// ---------------------------------------------------------------------------
// Voice Activity Detection (`router_voice_forward.go`)
// ---------------------------------------------------------------------------

/// Audio level (0 = loudest, 127 = silence) at or below which a reading counts
/// as voice activity (`router_voice_forward.go:vadSpeakThreshold`).
pub const VAD_SPEAK_THRESHOLD: u8 = 55;
/// How long speaking state is held after the last voice-active reading
/// (`router_voice_forward.go:vadHangover`).
pub const VAD_HANGOVER: i64 = 300 * MILLISECOND;

/// Per-track voice activity state machine fed with RFC 6464 `ssrc-audio-level`
/// readings (`router_voice_forward.go:vad`).
#[derive(Debug, Clone, Default)]
pub struct Vad {
    speaking: bool,
    last_voice: Time,
}

impl Vad {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feeds one audio-level reading at `now`, returning `(speaking, changed)`.
    pub fn update(&mut self, level: u8, now: Time) -> (bool, bool) {
        if level <= VAD_SPEAK_THRESHOLD {
            self.last_voice = now;
            if !self.speaking {
                self.speaking = true;
                return (true, true);
            }
            return (true, false);
        }
        if self.speaking && now.sub(self.last_voice) >= VAD_HANGOVER {
            self.speaking = false;
            return (false, true);
        }
        (self.speaking, false)
    }
}

/// Extracts the RFC 6464 audio level (0 = loudest, 127 = silence) from `pkt`'s
/// header extension `ext_id` (`router_voice_forward.go:audioLevel`).
pub fn audio_level(pkt: &RtpPacket, ext_id: u8) -> Option<u8> {
    let ext = pkt.header.get_extension(ext_id)?;
    ext.first().map(|&b| b & 0x7f)
}

// ---------------------------------------------------------------------------
// Traits & Snapshot Types
// ---------------------------------------------------------------------------

/// Inbound RTP packet reader matching Go's `TrackReader`.
pub trait TrackReader: Send + Sync {
    fn read_rtp(&self) -> Option<RtpPacket>;
    fn read_rtp_timeout(&self, _timeout: Duration) -> Result<Option<RtpPacket>, PeerError> {
        match self.read_rtp() {
            Some(pkt) => Ok(Some(pkt)),
            None => Err(PeerError::Other("track closed".to_owned())),
        }
    }
    fn track_id(&self) -> &str {
        ""
    }
}

/// Inbound video track reader adding simulcast RID, SSRC, and codec metadata
/// (`VideoTrackReader`).
pub trait VideoTrackReader: TrackReader {
    fn rid(&self) -> &str;
    fn ssrc(&self) -> u32;
    fn codec(&self) -> RtpCodecParameters {
        RtpCodecParameters {
            capability: RtpCodecCapability {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: String::new(),
                ..RtpCodecCapability::default()
            },
            payload_type: 96,
        }
    }
    fn read_rtp_with_codec(&self) -> Option<(RtpPacket, RtpCodecParameters)> {
        self.read_rtp().map(|pkt| (pkt, self.codec()))
    }
    fn read_rtp_timeout_with_codec(
        &self,
        timeout: Duration,
    ) -> Result<Option<(RtpPacket, RtpCodecParameters)>, PeerError> {
        self.read_rtp_timeout(timeout)
            .map(|opt| opt.map(|pkt| (pkt, self.codec())))
    }
}

/// RTCP feedback writer (PLI/FIR) matching Go's `RTCPWriter`.
pub trait RtcpWriter: Send + Sync {
    fn write_pli(&self, media_ssrc: u32) -> Result<(), MediaWriteError>;
}

impl TrackReader for RemoteTrack {
    fn read_rtp(&self) -> Option<RtpPacket> {
        RemoteTrack::read_rtp(self)
    }

    fn read_rtp_timeout(&self, timeout: Duration) -> Result<Option<RtpPacket>, PeerError> {
        RemoteTrack::read_rtp_timeout(self, timeout)
    }

    fn track_id(&self) -> &str {
        RemoteTrack::id(self)
    }
}

impl VideoTrackReader for RemoteTrack {
    fn rid(&self) -> &str {
        RemoteTrack::rid(self)
    }

    fn ssrc(&self) -> u32 {
        RemoteTrack::ssrc(self)
    }

    fn codec(&self) -> RtpCodecParameters {
        RemoteTrack::codec(self)
    }

    fn read_rtp_with_codec(&self) -> Option<(RtpPacket, RtpCodecParameters)> {
        RemoteTrack::read_rtp_with_codec(self)
    }

    fn read_rtp_timeout_with_codec(
        &self,
        timeout: Duration,
    ) -> Result<Option<(RtpPacket, RtpCodecParameters)>, PeerError> {
        RemoteTrack::read_rtp_timeout_with_codec(self, timeout)
    }
}

impl RtcpWriter for PeerConnectionWrapper {
    fn write_pli(&self, media_ssrc: u32) -> Result<(), MediaWriteError> {
        self.write_rtcp_pli(media_ssrc)
            .map_err(|e| Box::new(e) as MediaWriteError)
    }
}

/// Member count for a single channel (`router.go:ChannelStats`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelStats {
    pub channel_id: i64,
    pub members: usize,
}

/// Aggregate snapshot of router membership (`router.go:RouterStats`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouterStats {
    pub channels: usize,
    pub clients: usize,
    pub per_channel: Vec<ChannelStats>,
}

pub type CanTalkFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type CanVideoFn = Arc<dyn Fn(&str) -> bool + Send + Sync>;
pub type OnSpeakingFn = Arc<dyn Fn(&str, bool) + Send + Sync>;
pub type OnForwardFn = Arc<dyn Fn(&str, usize) + Send + Sync>;
pub type OnRenegotiateFn = Arc<dyn Fn(&str) + Send + Sync>;
pub type ChannelAudioLookupFn = Arc<dyn Fn(i64) -> ChannelAudio + Send + Sync>;
pub type PublisherGuardFn = Arc<dyn Fn(PublisherAccess) -> bool + Send + Sync>;

// ---------------------------------------------------------------------------
// Internal Router Structures
// ---------------------------------------------------------------------------

const VIDEO_SEEN_REFRESH: i64 = 100 * MILLISECOND;
const KEYFRAME_SWEEP_THRESHOLD: usize = 64;
const DEFAULT_VIDEO_ADMISSION_WAIT: Duration = Duration::from_secs(6);

struct PubSlot {
    track: Arc<LocalTrack>,
    sender_id: RTCRtpSenderId,
    egress: Option<Arc<MediaEgressStream>>,
    egress_registry: Option<Arc<MediaEgressRegistry>>,
    egress_binding_id: String,
    pacer: Option<Arc<MediaPacer>>,
    audio_mu: Mutex<AudioContinuity>,
    /// Latest report of the listener about this voice.
    receiver_report: Mutex<Option<(ReceptionReport, Time)>>,
    video_mu: Mutex<PubSlotVideoState>,
    video_source: AtomicU32,
    video_startup_epoch: AtomicU64,
    gop_refill: GopRefillTracker,
}

#[derive(Clone)]
struct BackfillMeta {
    delivery: MediaDelivery,
    guard: Option<MediaGuard>,
    policy_revision: u64,
    rid: String,
    source_ssrc: u32,
    source_ts: u32,
}

struct PubSlotVideoState {
    continuity: VideoContinuity,
    watch_epoch: u64,
    h265_unit_id: Option<(u32, u32, u16)>,
    backfill: GopBackfillQueue<BackfillMeta>,
    keyframe_gate: FeedbackGate,
}

impl PubSlot {
    fn new(
        track: Arc<LocalTrack>,
        egress: Option<Arc<MediaEgressStream>>,
        egress_registry: Option<Arc<MediaEgressRegistry>>,
        egress_binding_id: String,
        pacer: Option<Arc<MediaPacer>>,
    ) -> Self {
        let sender_id = track.sender_id();
        Self {
            track,
            sender_id,
            egress,
            egress_registry,
            egress_binding_id,
            pacer,
            audio_mu: Mutex::new(AudioContinuity::new()),
            receiver_report: Mutex::new(None),
            video_mu: Mutex::new(PubSlotVideoState {
                continuity: VideoContinuity::new(),
                watch_epoch: 0,
                h265_unit_id: None,
                backfill: GopBackfillQueue::new(),
                keyframe_gate: FeedbackGate::default(),
            }),
            video_source: AtomicU32::new(0),
            video_startup_epoch: AtomicU64::new(0),
            gop_refill: GopRefillTracker::new(),
        }
    }

    fn enqueue_ticketed(
        &self,
        pkt: &RtpPacket,
        ticket: MediaTicket,
        now: Time,
    ) -> Result<bool, MediaWriteError> {
        if let Some(ref egress) = self.egress {
            let Some(mut ticketed) = egress.prepare(pkt, ticket, now) else {
                return Ok(false);
            };
            ticketed.header.ssrc = self.track.ssrc();
            if let Some(ref pacer) = self.pacer {
                pacer
                    .write_at(&ticketed.header, &ticketed.payload, now)
                    .map_err(|e| Box::new(e) as MediaWriteError)?;
                return Ok(true);
            }
            self.track.write_rtp(&ticketed)?;
            return Ok(true);
        }
        self.track.write_rtp(pkt)?;
        Ok(true)
    }

    fn video_backlog_ns(&self) -> i64 {
        self.pacer.as_ref().map_or(0, |p| p.video_backlog())
    }

    fn video_drain_ns(&self, extra_bytes: usize) -> i64 {
        self.pacer
            .as_ref()
            .map_or(0, |p| p.video_drain(extra_bytes))
    }

    fn stop_egress(&self) {
        let ssrc = self.track.ssrc();
        if let Some(ref egress) = self.egress {
            egress.stop();
            if let Some(ref reg) = self.egress_registry {
                // Leave a fail-closed tombstone until rtc actually unbinds the
                // sender so deferred removals cannot emit cached retransmissions.
                reg.retire(&self.egress_binding_id, egress);
            }
        }
        if let Some(ref pacer) = self.pacer {
            pacer.remove_stream(ssrc, 0);
        }
    }
}

#[derive(Default)]
struct PubTrack {
    audio: HashMap<String, Arc<PubSlot>>,
    video: HashMap<String, Arc<PubSlot>>,
}

#[derive(Clone)]
struct SlotClaim {
    live: Arc<AtomicBool>,
    token: u64,
    track_id: String,
    gop: Option<Arc<GopCache>>,
    native: Option<Arc<PeerConnectionWrapper>>,
}

#[derive(Clone)]
struct NativePeerEntry {
    pc: Arc<PeerConnectionWrapper>,
    owner: Arc<PeerConnectionWrapper>,
    wake: Arc<(Mutex<u64>, Condvar)>,
}

#[derive(Clone)]
enum OutputTarget {
    Slot(Arc<PubSlot>),
    Tap(Arc<dyn TrackWriter>),
    ScopedTap(Arc<dyn ScopedTrackWriter>),
}

#[derive(Clone)]
struct MediaOutput {
    delivery: MediaDelivery,
    target: OutputTarget,
}

#[derive(Clone)]
struct VoiceHandlers {
    can_talk: Option<CanTalkFn>,
    on_speaking: Option<OnSpeakingFn>,
    on_forward: Option<OnForwardFn>,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct VideoIngressKey {
    publisher: String,
    slot: String,
    rid: String,
}

#[derive(Clone, Hash, PartialEq, Eq)]
struct VideoSourceRef {
    publisher: String,
    slot: String,
}

struct PendingTrackRemoval {
    pc: Option<Arc<PeerConnectionWrapper>>,
    slot: Arc<PubSlot>,
}

#[derive(Default)]
struct RouterState {
    media_policy: MediaPolicy,
    members: HashMap<i64, BTreeSet<String>>,
    client_chan: HashMap<String, i64>,
    pub_tracks: HashMap<String, HashMap<String, PubTrack>>,
    pub_peers: HashMap<String, Arc<PeerConnectionWrapper>>,
    outputs: HashMap<String, Arc<dyn TrackWriter>>,
    scoped_outputs: HashMap<String, Arc<dyn ScopedTrackWriter>>,
    video_outputs: HashMap<String, Arc<dyn TrackWriter>>,
    scoped_video_outputs: HashMap<String, Arc<dyn ScopedTrackWriter>>,
    rtcp_writers: HashMap<String, Arc<dyn RtcpWriter>>,
    video_sources: HashMap<String, HashMap<String, HashMap<String, u32>>>,
    video_codecs: HashMap<VideoSourceRef, RtpCodecCapability>,
    video_seen: HashMap<VideoSourceRef, HashMap<String, Time>>,
    layer_prefs: HashMap<String, String>,
    audio_ingress: HashMap<(String, String), Arc<AudioIngressDiagnostic>>,
    video_ingress: HashMap<VideoIngressKey, Arc<VideoIngressDiagnostic>>,
    gop_caches: HashMap<VideoIngressKey, Arc<GopCache>>,
    whispers: BTreeMap<String, WhisperConfig>,
    whisper_pairs: HashMap<String, HashSet<String>>,
    track_slots: HashMap<String, HashMap<String, String>>,
    native_slots: HashMap<String, HashMap<String, String>>,
    native_peers: HashMap<String, NativePeerEntry>,
    slot_claims: HashMap<String, HashMap<String, SlotClaim>>,
    track_wake: HashMap<String, Arc<(Mutex<u64>, Condvar)>>,
    slot_epoch: u64,
    defer_track_removals: bool,
    track_removals: Vec<PendingTrackRemoval>,
    can_talk: Option<CanTalkFn>,
    can_video: Option<CanVideoFn>,
    media_guard: Option<MediaGuard>,
    publisher_guard: Option<PublisherGuardFn>,
    on_speaking: Option<OnSpeakingFn>,
    on_forward: Option<OnForwardFn>,
    on_renegotiate: Option<OnRenegotiateFn>,
    channel_audio: Option<ChannelAudioLookupFn>,
}

type VoiceFanoutEntry = (Option<MediaGuard>, Vec<MediaOutput>);

/// Core SFU audio/video router (`router.go:Router`).
pub struct Router {
    state: RwLock<RouterState>,
    echo_scope: Arc<RwLock<EchoScope>>,
    whisper_scope: Arc<RwLock<WhisperScopeTable>>,
    watch_mgr: Arc<RwLock<VideoWatchManager>>,
    video_limits: Arc<VideoLimitsState>,
    video_previews: VideoPreviewCache,
    source_timing: Arc<SourceTimingTable>,
    timing: StreamTimingCoordinator,
    keyframe_mu: Mutex<HashMap<u32, Time>>,
    keyframe_write_mu: Arc<Mutex<HashSet<u32>>>,
    voice_handlers: RwLock<VoiceHandlers>,
    voice_fanouts: Mutex<HashMap<String, VoiceFanoutEntry>>,
    video_admission_wait: Mutex<Duration>,
}

impl Router {
    /// Constructs a new empty SFU [`Router`] (`router.go:NewRouter`).
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: RwLock::new(RouterState::default()),
            echo_scope: Arc::new(RwLock::new(EchoScope::new())),
            whisper_scope: Arc::new(RwLock::new(WhisperScopeTable::new())),
            watch_mgr: Arc::new(RwLock::new(VideoWatchManager::new())),
            video_limits: Arc::new(VideoLimitsState::new()),
            video_previews: VideoPreviewCache::new(),
            source_timing: Arc::new(SourceTimingTable::new()),
            timing: StreamTimingCoordinator::new(),
            keyframe_mu: Mutex::new(HashMap::new()),
            keyframe_write_mu: Arc::new(Mutex::new(HashSet::new())),
            voice_handlers: RwLock::new(VoiceHandlers {
                can_talk: None,
                on_speaking: None,
                on_forward: None,
            }),
            voice_fanouts: Mutex::new(HashMap::new()),
            video_admission_wait: Mutex::new(DEFAULT_VIDEO_ADMISSION_WAIT),
        })
    }

    /// Overrides the bounded video publish-admission retry window (default 6 s).
    pub fn set_video_admission_wait(&self, wait: Duration) {
        *self
            .video_admission_wait
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = wait;
    }

    fn invalidate_voice_fanouts(&self) {
        self.voice_fanouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub fn set_media_policy(&self, policy: MediaPolicy) {
        // Lock `video_limits.policy_mu` BEFORE `self.state` to match
        // `Voice::commit_video_limits` and keep bounds coherent with `watch_mgr`.
        self.video_limits.with_policy_read(|snap| {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.media_policy = policy;
            self.watch_mgr
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .set_video_policy(snap.bounds, policy.e2ee);
        });
    }

    pub fn set_renegotiate_hook(&self, hook: Option<OnRenegotiateFn>) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .on_renegotiate = hook;
    }

    pub fn set_handlers(&self, can_talk: Option<CanTalkFn>, on_speaking: Option<OnSpeakingFn>) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.can_talk = can_talk.clone();
        st.on_speaking = on_speaking.clone();
        let on_forward = st.on_forward.clone();
        drop(st);
        *self
            .voice_handlers
            .write()
            .unwrap_or_else(|e| e.into_inner()) = VoiceHandlers {
            can_talk,
            on_speaking,
            on_forward,
        };
    }

    pub fn set_video_handlers(&self, can_video: Option<CanVideoFn>) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .can_video = can_video;
    }

    pub fn set_forward_observer(&self, on_forward: Option<OnForwardFn>) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.on_forward = on_forward.clone();
        let can_talk = st.can_talk.clone();
        let on_speaking = st.on_speaking.clone();
        drop(st);
        *self
            .voice_handlers
            .write()
            .unwrap_or_else(|e| e.into_inner()) = VoiceHandlers {
            can_talk,
            on_speaking,
            on_forward,
        };
    }

    pub fn set_media_guard(&self, guard: Option<MediaGuard>) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .media_guard = guard;
        self.voice_fanouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Installs a permission snapshot, removes the pairs it forbids and restores
    /// those it allows again (`publisher_access.go:SetPublisherGuard`).
    pub fn set_publisher_guard(&self, guard: Option<PublisherGuardFn>) {
        let (renegotiate, hook, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;
            st.publisher_guard = guard.clone();
            {
                let mut wm = self.watch_mgr.write().unwrap_or_else(|e| e.into_inner());
                match guard {
                    Some(g) => wm.set_publisher_guard(Some(move |access| g(access))),
                    None => wm.set_publisher_guard(None::<fn(PublisherAccess) -> bool>),
                }
            }
            let mut reneg = self.prune_publishers_locked(&mut st);
            let subs: Vec<String> = st.pub_peers.keys().cloned().collect();
            for sub in subs {
                if self.restore_subscriber_locked(&mut st, &sub) {
                    reneg.insert(sub);
                }
            }
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (reneg, st.on_renegotiate.clone(), removals)
        };
        self.invalidate_voice_fanouts();
        flush_track_removals(removals);
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
    }

    /// Adds every allowed but missing pair for one subscriber
    /// (`publisher_access.go:restoreSubscriberLocked`).
    fn restore_subscriber_locked(&self, st: &mut RouterState, subscriber: &str) -> bool {
        let Some(&channel_id) = st.client_chan.get(subscriber) else {
            return false;
        };
        let echo = channel_id == self.echo_channel();
        let mut changed = false;
        for publisher in st.members.get(&channel_id).cloned().unwrap_or_default() {
            if (publisher != subscriber || echo)
                && self.add_publisher_locked(st, subscriber, &publisher)
            {
                changed = true;
            }
        }
        let whisperers: Vec<String> = st
            .whispers
            .iter()
            .filter(|(id, cfg)| {
                cfg.active
                    && self
                        .whisper_targets_locked(st, id, cfg)
                        .contains(subscriber)
            })
            .map(|(id, _)| id.clone())
            .collect();
        for publisher in whisperers {
            if self.add_publisher_locked(st, subscriber, &publisher) {
                st.whisper_pairs
                    .entry(publisher)
                    .or_default()
                    .insert(subscriber.to_owned());
                changed = true;
            }
        }
        changed
    }

    /// Rebuilds audio outputs whose egress stream was stopped; they would stay
    /// announced and silent (`publisher_access.go:repairSubscriberLocked`).
    fn repair_subscriber_locked(&self, st: &mut RouterState, subscriber: &str) -> bool {
        let stopped: Vec<(String, String)> = st
            .pub_tracks
            .get(subscriber)
            .into_iter()
            .flatten()
            .flat_map(|(publisher, tracks)| {
                tracks
                    .audio
                    .iter()
                    .filter(|(_, slot)| slot.egress.as_ref().is_some_and(|e| !e.active()))
                    .map(|(name, _)| (publisher.clone(), name.clone()))
            })
            .collect();
        let mut changed = false;
        for (publisher, slot) in stopped {
            warn!(
                subscriber_id = subscriber,
                publisher_id = %publisher,
                slot = %slot,
                "router: rebuilding stopped audio output"
            );
            self.remove_slot_locked(st, subscriber, &publisher, &slot);
            changed |= self.add_slot_locked(st, subscriber, &publisher, &slot);
        }
        changed
    }

    pub fn set_channel_audio_lookup(&self, lookup: Option<ChannelAudioLookupFn>) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .channel_audio = lookup;
    }

    pub fn channel_audio_for(&self, client_id: &str) -> ChannelAudio {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(ref lookup) = st.channel_audio else {
            return ChannelAudio::default();
        };
        let Some(&ch) = st.client_chan.get(client_id) else {
            return ChannelAudio::default();
        };
        lookup(ch)
    }

    pub fn channel_of(&self, client_id: &str) -> Option<i64> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .client_chan
            .get(client_id)
            .copied()
    }

    pub fn echo_channel(&self) -> i64 {
        self.echo_scope
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .echo_channel()
    }

    /// Sets the echo loopback test channel (`router.go:SetEchoChannel`).
    pub fn set_echo_channel(&self, channel_id: i64) {
        let (renegotiate, hook, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;
            {
                let mut echo = self.echo_scope.write().unwrap_or_else(|e| e.into_inner());
                echo.set_echo_channel(channel_id);
                echo.refresh(&st.members, &st.client_chan);
            }
            self.refresh_whisper_scopes_locked(&mut st);
            let mut reneg = self.prune_publishers_locked(&mut st);
            if channel_id != 0
                && let Some(members) = st.members.get(&channel_id).cloned()
            {
                for client in members {
                    if self.add_publisher_locked(&mut st, &client, &client) {
                        reneg.insert(client);
                    }
                }
            }
            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (reneg, hook, removals)
        };
        self.invalidate_voice_fanouts();
        flush_track_removals(removals);
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
    }

    /// Joins `client_id` to `channel_id`, moving it from any previous channel
    /// (`router.go:JoinChannel`).
    pub fn join_channel(&self, channel_id: i64, client_id: &str) {
        let (renegotiate, hook, removals, members_len, video_sources) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;

            if let Some(&prev) = st.client_chan.get(client_id)
                && prev != channel_id
            {
                self.leave_channel_locked(&mut st, prev, client_id);
                self.remove_pairs_locked(&mut st, prev, client_id);
            }

            st.members
                .entry(channel_id)
                .or_default()
                .insert(client_id.to_owned());
            st.client_chan.insert(client_id.to_owned(), channel_id);
            self.watch_mgr
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .join_channel(channel_id, client_id);
            self.echo_scope
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .refresh(&st.members, &st.client_chan);
            self.refresh_whisper_scopes_locked(&mut st);

            let mut reneg = self.prune_publishers_locked(&mut st);
            let members: Vec<String> = st
                .members
                .get(&channel_id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            let members_len = members.len();
            for other in &members {
                if other == client_id {
                    continue;
                }
                if self.add_publisher_locked(&mut st, client_id, other) {
                    reneg.insert(client_id.to_owned());
                }
                if self.add_publisher_locked(&mut st, other, client_id) {
                    reneg.insert(other.clone());
                }
            }
            let echo_ch = self.echo_channel();
            if channel_id == echo_ch
                && echo_ch != 0
                && self.add_publisher_locked(&mut st, client_id, client_id)
            {
                reneg.insert(client_id.to_owned());
            }

            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            let video_sources = self.video_startup_sources_locked(&st, channel_id, client_id);
            (reneg, hook, removals, members_len, video_sources)
        };
        self.invalidate_voice_fanouts();
        flush_track_removals(removals);
        self.request_startup_keyframes(&video_sources);
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
        debug!(
            channel_id,
            client_id,
            members = members_len,
            "router: client joined channel"
        );
    }

    /// Removes `client_id` from `channel_id` and tears down pairs (`router.go:LeaveChannel`).
    pub fn leave_channel(&self, channel_id: i64, client_id: &str) {
        let (renegotiate, hook, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;
            self.leave_channel_locked(&mut st, channel_id, client_id);
            let reneg = self.remove_pairs_locked(&mut st, channel_id, client_id);
            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (reneg, hook, removals)
        };
        self.invalidate_voice_fanouts();
        flush_track_removals(removals);
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
    }

    /// Video sources in `channel_id` that `client_id` consumes, as a recorder tap
    /// or through its watches, with the wanted layer
    /// (`video_startup.go:videoStartupPublishersLocked`).
    fn video_startup_sources_locked(
        &self,
        st: &RouterState,
        channel_id: i64,
        client_id: &str,
    ) -> Vec<(String, String, String)> {
        let consumed = if st.video_outputs.contains_key(client_id) {
            st.members
                .get(&channel_id)
                .into_iter()
                .flatten()
                .flat_map(|publisher| {
                    [SLOT_CAM, SLOT_SCREEN]
                        .into_iter()
                        .filter(|slot| self.video_recording_consumer_locked(st, publisher, slot))
                        .map(|slot| (publisher.clone(), slot.to_owned(), "h".to_owned()))
                })
                .collect()
        } else {
            self.watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .watched_streams(client_id)
        };
        consumed
            .into_iter()
            .filter(|(publisher, slot, _)| {
                publisher != client_id
                    && st
                        .video_sources
                        .get(publisher)
                        .is_some_and(|slots| slots.contains_key(slot))
            })
            .collect()
    }

    fn request_startup_keyframes(&self, sources: &[(String, String, String)]) {
        for (publisher, slot, layer) in sources {
            self.request_keyframe_with_reason(
                publisher,
                slot,
                layer,
                KeyframeRequestReason::ConsumerStart,
                false,
            );
        }
    }

    fn leave_channel_locked(&self, st: &mut RouterState, channel_id: i64, client_id: &str) {
        if let Some(set) = st.members.get_mut(&channel_id) {
            set.remove(client_id);
            if set.is_empty() {
                st.members.remove(&channel_id);
            }
        }
        if st.client_chan.get(client_id).copied() == Some(channel_id) {
            self.watch_mgr
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .leave_channel(client_id);
            self.video_previews.remove(client_id, SLOT_SCREEN);
            self.forget_voice_fanout(client_id);
            st.client_chan.remove(client_id);
        }
        self.echo_scope
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .refresh(&st.members, &st.client_chan);
        self.refresh_whisper_scopes_locked(st);
    }

    fn remove_pairs_locked(
        &self,
        st: &mut RouterState,
        channel_id: i64,
        client_id: &str,
    ) -> HashSet<String> {
        let mut out = HashSet::new();
        let others: Vec<String> = st
            .members
            .get(&channel_id)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        for other in others {
            if other == client_id {
                continue;
            }
            if self.remove_publisher_locked(st, client_id, &other) {
                out.insert(client_id.to_owned());
            }
            if self.remove_publisher_locked(st, &other, client_id) {
                out.insert(other);
            }
        }
        self.remove_publisher_locked(st, client_id, client_id);
        out.remove(client_id);
        out
    }

    /// Snapshot of active channels and client counts (`router.go:Stats`).
    pub fn stats(&self) -> RouterStats {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut per_channel: Vec<ChannelStats> = st
            .members
            .iter()
            .map(|(&channel_id, set)| ChannelStats {
                channel_id,
                members: set.len(),
            })
            .collect();
        per_channel.sort_by_key(|c| c.channel_id);
        RouterStats {
            channels: st.members.len(),
            clients: st.client_chan.len(),
            per_channel,
        }
    }

    /// Creates missing publisher output tracks for `client_id` and its channel
    /// peers (`router_peers.go:EnsurePublishers`).
    pub fn ensure_publishers(&self, client_id: &str) {
        let (renegotiate, hook, video_sources) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let Some(&channel_id) = st.client_chan.get(client_id) else {
                return;
            };
            let mut reneg = HashSet::new();
            let others: Vec<String> = st
                .members
                .get(&channel_id)
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            for other in others {
                if other == client_id {
                    continue;
                }
                if self.add_publisher_locked(&mut st, client_id, &other) {
                    reneg.insert(client_id.to_owned());
                }
                if self.add_publisher_locked(&mut st, &other, client_id) {
                    reneg.insert(other);
                }
            }
            let echo_ch = self.echo_channel();
            if channel_id == echo_ch
                && echo_ch != 0
                && self.add_publisher_locked(&mut st, client_id, client_id)
            {
                reneg.insert(client_id.to_owned());
            }
            if let Some(cfg) = st.whispers.get(client_id).cloned()
                && cfg.active
            {
                let targets = self.whisper_targets_locked(&st, client_id, &cfg);
                for sub in targets {
                    if self.add_publisher_locked(&mut st, &sub, client_id) {
                        st.whisper_pairs
                            .entry(client_id.to_owned())
                            .or_default()
                            .insert(sub.clone());
                        reneg.insert(sub);
                    }
                }
            }
            let video_sources = self.video_startup_sources_locked(&st, channel_id, client_id);
            (reneg, st.on_renegotiate.clone(), video_sources)
        };
        self.request_startup_keyframes(&video_sources);
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
    }

    /// Replaces the whisper configuration for `client_id` (`router_peers.go:SetWhisper`).
    pub fn set_whisper(&self, client_id: &str, clients: &[&str], channels: &[i64], active: bool) {
        let cfg = WhisperConfig {
            active,
            revision: 0,
            clients: clients.iter().map(|s| (*s).to_owned()).collect(),
            channels: channels.iter().copied().collect(),
        };
        let (renegotiate, hook, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;
            let old = st.whispers.insert(client_id.to_owned(), cfg.clone());
            self.refresh_whisper_scopes_locked(&mut st);

            let mut reneg = HashSet::new();
            if cfg.active {
                let targets = self.whisper_targets_locked(&st, client_id, &cfg);
                for sub in targets {
                    if self.add_publisher_locked(&mut st, &sub, client_id) {
                        st.whisper_pairs
                            .entry(client_id.to_owned())
                            .or_default()
                            .insert(sub.clone());
                        reneg.insert(sub);
                    }
                }
            }
            if let Some(old_cfg) = old
                && old_cfg.active
            {
                let keep = if cfg.active {
                    self.whisper_targets_locked(&st, client_id, &cfg)
                } else {
                    BTreeSet::new()
                };
                let old_targets = self.whisper_targets_locked(&st, client_id, &old_cfg);
                for sub in old_targets {
                    if keep.contains(&sub) {
                        continue;
                    }
                    let was_whisper_pair = st
                        .whisper_pairs
                        .get_mut(client_id)
                        .is_some_and(|s| s.remove(&sub));
                    if !was_whisper_pair {
                        continue;
                    }
                    if let (Some(&ch_sub), Some(&ch_pub)) =
                        (st.client_chan.get(&sub), st.client_chan.get(client_id))
                        && ch_sub == ch_pub
                    {
                        continue;
                    }
                    if self.remove_publisher_locked(&mut st, &sub, client_id) {
                        reneg.insert(sub);
                    }
                }
                if st
                    .whisper_pairs
                    .get(client_id)
                    .is_some_and(HashSet::is_empty)
                {
                    st.whisper_pairs.remove(client_id);
                }
            }
            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (reneg, hook, removals)
        };
        self.invalidate_voice_fanouts();
        flush_track_removals(removals);
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
    }

    /// Returns the active whisper target client IDs for `client_id`
    /// (`router_peers.go:WhisperTargets`).
    pub fn whisper_targets(&self, client_id: &str) -> Vec<String> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(cfg) = st.whispers.get(client_id) else {
            return Vec::new();
        };
        if !cfg.active {
            return Vec::new();
        }
        self.whisper_targets_locked(&st, client_id, cfg)
            .into_iter()
            .collect()
    }

    fn whisper_targets_locked(
        &self,
        st: &RouterState,
        client_id: &str,
        cfg: &WhisperConfig,
    ) -> BTreeSet<String> {
        let echo = self.echo_scope.read().unwrap_or_else(|e| e.into_inner());
        let mut out = BTreeSet::new();
        if echo.in_echo(client_id, &st.client_chan) {
            return out;
        }
        for c in &cfg.clients {
            if !echo.in_echo(c, &st.client_chan) {
                out.insert(c.clone());
            }
        }
        let echo_ch = echo.echo_channel();
        for &ch in &cfg.channels {
            if echo_ch != 0 && ch == echo_ch {
                continue;
            }
            if let Some(members) = st.members.get(&ch) {
                for m in members {
                    out.insert(m.clone());
                }
            }
        }
        out.remove(client_id);
        out
    }

    fn refresh_whisper_scopes_locked(&self, st: &mut RouterState) {
        let echo = self.echo_scope.read().unwrap_or_else(|e| e.into_inner());
        let mut ws = self
            .whisper_scope
            .write()
            .unwrap_or_else(|e| e.into_inner());
        ws.refresh(&mut st.whispers, &echo, &st.members, &st.client_chan);
    }

    /// Registers an audio recorder tap writer (`router_peers.go:AddOutput`).
    pub fn add_output(&self, tap_id: &str, writer: Arc<dyn TrackWriter>) {
        if let Some(scoped) = Arc::clone(&writer).as_scoped() {
            return self.add_scoped_output(tap_id, scoped);
        }
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .outputs
            .insert(tap_id.to_owned(), writer);
        self.voice_fanouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Registers a scoped audio recorder tap writer.
    pub fn add_scoped_output(&self, tap_id: &str, writer: Arc<dyn ScopedTrackWriter>) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.scoped_outputs
            .insert(tap_id.to_owned(), Arc::clone(&writer));
        st.outputs.insert(tap_id.to_owned(), writer);
        self.voice_fanouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    /// Registers a video recorder tap writer (`router_video_read.go:addVideoOutput`).
    pub fn add_video_output(&self, tap_id: &str, writer: Arc<dyn TrackWriter>) {
        if let Some(scoped) = Arc::clone(&writer).as_scoped() {
            return self.add_scoped_video_output(tap_id, scoped);
        }
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .video_outputs
            .insert(tap_id.to_owned(), writer);
    }

    /// Registers a scoped video recorder tap writer.
    pub fn add_scoped_video_output(&self, tap_id: &str, writer: Arc<dyn ScopedTrackWriter>) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.scoped_video_outputs
            .insert(tap_id.to_owned(), Arc::clone(&writer));
        st.video_outputs.insert(tap_id.to_owned(), writer);
    }

    /// Registers an RTCP writer for `client_id` (for testing or non-PeerConnection publishers).
    pub fn set_rtcp_writer(&self, client_id: &str, writer: Arc<dyn RtcpWriter>) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .rtcp_writers
            .insert(client_id.to_owned(), writer);
    }

    /// Attaches a live [`PeerConnectionWrapper`] to this router, wiring inbound
    /// tracks to read loops and inbound RTCP PLI/FIR to keyframe relay
    /// (`router_peers.go:AttachPeer`).
    pub fn attach_peer(self: &Arc<Self>, client_id: &str, pc: Arc<PeerConnectionWrapper>) {
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.pub_peers.insert(client_id.to_owned(), Arc::clone(&pc));
            st.rtcp_writers
                .insert(client_id.to_owned(), Arc::clone(&pc) as Arc<dyn RtcpWriter>);
        }

        let router_for_track = Arc::downgrade(self);
        let cid_for_track = client_id.to_owned();
        let pc_for_track = Arc::downgrade(&pc);
        pc.set_on_track(Arc::new(move |remote: Arc<RemoteTrack>| {
            let (Some(router), Some(pc_clone)) =
                (router_for_track.upgrade(), pc_for_track.upgrade())
            else {
                return;
            };
            let cid = cid_for_track.clone();
            thread::spawn(move || {
                router.browser_track_loop(&cid, &pc_clone, remote);
            });
        }));

        let router_for_rtcp = Arc::downgrade(self);
        let cid_for_rtcp = client_id.to_owned();
        let connection = pc.inner.peer_instance_id;
        pc.set_on_rtcp(Arc::new(move |rtcp: InboundRtcp| {
            let Some(router) = router_for_rtcp.upgrade() else {
                return;
            };
            match rtcp {
                InboundRtcp::Pli { media_ssrc } => {
                    router.relay_keyframe_by_ssrc(&cid_for_rtcp, media_ssrc);
                }
                InboundRtcp::Fir { media_ssrcs } => {
                    for ssrc in media_ssrcs {
                        router.relay_keyframe_by_ssrc(&cid_for_rtcp, ssrc);
                    }
                }
                InboundRtcp::SenderReport { report, clock_rate } => {
                    router.keep_source_report(&cid_for_rtcp, connection, &report, clock_rate);
                }
                InboundRtcp::ReceiverReports(reports) => {
                    router.record_audio_reports(&cid_for_rtcp, &reports);
                }
            }
        }));

        let router_for_startup = Arc::downgrade(self);
        let cid_for_startup = client_id.to_owned();
        pc.set_video_startup_handler(Arc::new(move || {
            if let Some(router) = router_for_startup.upgrade() {
                router.flush_watch_startup_for(&cid_for_startup);
            }
        }));
        debug!(client_id, "router: peer attached");
    }

    /// Evaluates pending watch startups for `subscriber_id` once its peer
    /// connection becomes ready (`video_watch_startup.go:flushWatchStartup`).
    pub fn flush_watch_startup_for(&self, subscriber_id: &str) {
        let now = now_time();
        let peer;
        let startup_state = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let pc = st.pub_peers.get(subscriber_id);
            peer = pc.cloned();
            let managed_egress = pc.is_some_and(|p| p.egress().is_some());
            let peer_connected =
                pc.is_some_and(|p| p.connection_state() == ConnectionState::Connected);
            let mut output_bound = HashMap::new();
            let mut output_startup_epoch = HashMap::new();
            if let Some(by_pub) = st.pub_tracks.get(subscriber_id) {
                for (pub_id, tracks) in by_pub {
                    for (slot, output) in &tracks.video {
                        let key = (pub_id.clone(), slot.clone());
                        let bound = output.egress.as_ref().is_some_and(|e| e.active());
                        output_bound.insert(key.clone(), bound);
                        output_startup_epoch
                            .insert(key, output.video_startup_epoch.load(Ordering::Acquire));
                    }
                }
            }
            let mut video_sources = HashMap::new();
            let mut has_rtcp_writer = HashMap::new();
            let mut gop_servable = HashMap::new();
            for (pub_id, by_slot) in &st.video_sources {
                for (slot, layers) in by_slot {
                    for (rid, &ssrc) in layers {
                        let k = (pub_id.clone(), slot.clone(), rid.clone());
                        video_sources.insert(k.clone(), ssrc);
                        let has_w = rtcp_writer_locked(&st, pub_id, slot, rid).is_some();
                        has_rtcp_writer.insert(k.clone(), has_w);
                        let servable = st
                            .gop_caches
                            .get(&VideoIngressKey {
                                publisher: pub_id.clone(),
                                slot: slot.clone(),
                                rid: rid.clone(),
                            })
                            .is_some_and(|c| {
                                c.servable(now, MIME_TYPE_H264)
                                    || c.servable(now, MIME_TYPE_H265)
                                    || c.servable(now, MIME_TYPE_VP8)
                            });
                        gop_servable.insert(k, servable);
                    }
                }
            }
            StartupOutputState {
                managed_egress,
                peer_connected,
                output_bound,
                output_startup_epoch,
                video_sources,
                has_rtcp_writer,
                gop_servable,
            }
        };

        let result = self
            .watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .flush_watch_startup(subscriber_id, &startup_state, now);
        for key in &result.stuck {
            info!(
                subscriber = %key.subscriber,
                publisher = %key.publisher,
                slot = %key.slot,
                "router: video watch has no picture after its last keyframe request"
            );
        }
        if let Ok(retry) = u64::try_from(result.retry_ns)
            && retry > 0
            && let Some(pc) = peer
        {
            pc.schedule_video_startup(Duration::from_nanos(retry));
        }
        for req in result.requests {
            self.request_keyframe_with_reason(
                &req.publisher,
                &req.slot,
                &req.rid,
                KeyframeRequestReason::WatchStart,
                true,
            );
        }
    }

    /// Attaches a publish-only native media peer (`router_slots.go:AttachNativePeer`).
    pub fn attach_native_peer(
        self: &Arc<Self>,
        publisher_id: &str,
        pc: Arc<PeerConnectionWrapper>,
        owner: Arc<PeerConnectionWrapper>,
    ) {
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(prev) = st.native_peers.get(publisher_id) {
                bump_wake(&prev.wake);
                self.source_timing
                    .forget_connection(publisher_id, prev.pc.inner.peer_instance_id);
            }
            st.native_peers.insert(
                publisher_id.to_owned(),
                NativePeerEntry {
                    pc: Arc::clone(&pc),
                    owner,
                    wake: Arc::new((Mutex::new(0), Condvar::new())),
                },
            );
            st.native_slots.remove(publisher_id);
        }

        let router_for_track = Arc::downgrade(self);
        let pid = publisher_id.to_owned();
        let pc_for_track = Arc::downgrade(&pc);
        pc.set_on_track(Arc::new(move |remote: Arc<RemoteTrack>| {
            let (Some(router), Some(pc_clone)) =
                (router_for_track.upgrade(), pc_for_track.upgrade())
            else {
                return;
            };
            let publisher = pid.clone();
            thread::spawn(move || {
                router.native_track_loop(&publisher, &pc_clone, remote);
            });
        }));

        let router_for_rtcp = Arc::downgrade(self);
        let publisher = publisher_id.to_owned();
        let connection = pc.inner.peer_instance_id;
        pc.set_on_rtcp(Arc::new(move |rtcp: InboundRtcp| {
            if let InboundRtcp::SenderReport { report, clock_rate } = rtcp
                && let Some(router) = router_for_rtcp.upgrade()
            {
                router.keep_source_report(&publisher, connection, &report, clock_rate);
            }
        }));
    }

    /// Keeps a sender report unless `connection` was detached meanwhile. The
    /// lock is held over both steps, as in the clean-up when a peer is detached.
    fn keep_source_report(
        &self,
        publisher_id: &str,
        connection: u64,
        report: &SenderReport,
        clock_rate: u32,
    ) {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let peer = st.pub_peers.get(publisher_id);
        let native = st.native_peers.get(publisher_id).map(|e| &e.pc);
        if peer
            .into_iter()
            .chain(native)
            .any(|pc| pc.inner.peer_instance_id == connection)
        {
            let now = now_time();
            self.source_timing
                .observe_from(publisher_id, connection, report, clock_rate, now);
        }
    }

    pub fn detach_native_peer(&self, publisher_id: &str, pc: &Arc<PeerConnectionWrapper>) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let matches = st
            .native_peers
            .get(publisher_id)
            .is_some_and(|e| Arc::ptr_eq(&e.pc, pc));
        if !matches {
            return;
        }
        self.source_timing
            .forget_connection(publisher_id, pc.inner.peer_instance_id);
        if let Some(entry) = st.native_peers.remove(publisher_id) {
            bump_wake(&entry.wake);
        }
        st.native_slots.remove(publisher_id);
        if let Some(claims) = st.slot_claims.get(publisher_id) {
            for claim in claims.values() {
                if claim.native.as_ref().is_some_and(|n| Arc::ptr_eq(n, pc)) {
                    claim.live.store(false, Ordering::Release);
                }
            }
        }
    }

    pub(crate) fn native_peer_owned_by(
        &self,
        publisher_id: &str,
        owner: &Arc<PeerConnectionWrapper>,
    ) -> Option<Arc<PeerConnectionWrapper>> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.native_peers
            .get(publisher_id)
            .filter(|e| Arc::ptr_eq(&e.owner, owner))
            .map(|e| Arc::clone(&e.pc))
    }

    /// Detaches `client_id` and leaves its channel (`router_peers.go:DetachPeer`).
    pub fn detach_peer(&self, client_id: &str) {
        self.detach_peer_internal(client_id, true, None);
    }

    /// Detaches `client_id` while keeping its channel membership and whisper
    /// intent for ICE rebuilds (`router_peers.go:DetachPeerKeepChannel`).
    pub fn detach_peer_keep_channel(&self, client_id: &str) {
        self.detach_peer_internal(client_id, false, None);
    }

    pub(crate) fn detach_peer_keep_channel_if(
        &self,
        client_id: &str,
        expected: &Arc<PeerConnectionWrapper>,
    ) {
        self.detach_peer_internal(client_id, false, Some(expected));
    }

    fn detach_peer_internal(
        &self,
        client_id: &str,
        leave_channel: bool,
        only: Option<&Arc<PeerConnectionWrapper>>,
    ) {
        let (renegotiate, hook, removals, channel_id) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(expected) = only
                && !st
                    .pub_peers
                    .get(client_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, expected))
            {
                return;
            }
            self.source_timing.forget_publisher(client_id);
            st.defer_track_removals = true;
            self.watch_mgr
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .invalidate_client(client_id);
            self.forget_voice_fanout(client_id);

            let removed_peer = st.pub_peers.remove(client_id);
            st.outputs.remove(client_id);
            st.scoped_outputs.remove(client_id);
            st.video_outputs.remove(client_id);
            st.scoped_video_outputs.remove(client_id);
            st.rtcp_writers.remove(client_id);
            if leave_channel {
                st.whispers.remove(client_id);
                self.refresh_whisper_scopes_locked(&mut st);
                st.layer_prefs.remove(client_id);
                self.video_previews.remove_publisher(client_id);
            }
            self.video_previews.remove(client_id, SLOT_SCREEN);
            st.whisper_pairs.remove(client_id);
            st.whisper_pairs.retain(|_, subs| {
                subs.remove(client_id);
                !subs.is_empty()
            });
            if let Some(departed) = st.video_sources.remove(client_id) {
                for layers in departed.values() {
                    for &ssrc in layers.values() {
                        self.forget_keyframe_source_locked(&st, ssrc);
                    }
                }
            }
            st.video_codecs.retain(|r, _| r.publisher != client_id);
            st.video_seen.retain(|r, _| r.publisher != client_id);
            if let Some(claims) = st.slot_claims.remove(client_id) {
                for claim in claims.values() {
                    claim.live.store(false, Ordering::Release);
                }
            }
            wake_track_readers_locked(&mut st, client_id);
            st.audio_ingress.retain(|(p, _), _| p != client_id);
            st.video_ingress.retain(|k, _| k.publisher != client_id);
            st.gop_caches.retain(|k, cache| {
                if k.publisher == client_id {
                    cache.invalidate();
                    false
                } else {
                    true
                }
            });
            if leave_channel {
                st.track_slots.remove(client_id);
            }
            if let Some(removed_tracks) = st.pub_tracks.remove(client_id) {
                for pub_track in removed_tracks.into_values() {
                    for slot in pub_track
                        .audio
                        .into_values()
                        .chain(pub_track.video.into_values())
                    {
                        slot.track.close();
                        st.track_removals.push(PendingTrackRemoval {
                            pc: removed_peer.clone(),
                            slot,
                        });
                    }
                }
            }
            let mut reneg = HashSet::new();
            let subs: Vec<String> = st.pub_tracks.keys().cloned().collect();
            for sub in subs {
                if st
                    .pub_tracks
                    .get(&sub)
                    .is_some_and(|m| m.contains_key(client_id))
                {
                    reneg.insert(sub.clone());
                    self.remove_publisher_locked(&mut st, &sub, client_id);
                }
            }
            let ch = st.client_chan.get(client_id).copied();
            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (reneg, hook, removals, ch)
        };
        flush_track_removals(removals);

        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
        if leave_channel {
            if let Some(ch) = channel_id {
                self.leave_channel(ch, client_id);
            }
            self.video_limits.remove_client(client_id);
        }
    }

    // -----------------------------------------------------------------------
    // Slot declaration & management (`router_slots.go`)
    // -----------------------------------------------------------------------

    /// Declares inbound track-ID -> slot mappings for a browser peer
    /// (`router_slots.go:SetTrackSlots`).
    pub fn set_track_slots(&self, publisher_id: &str, slots: &HashMap<String, String>) {
        self.set_track_slots_internal(publisher_id, slots, None);
    }

    /// Declares inbound track-ID -> slot mappings for a native peer
    /// (`router_slots.go:SetNativeTrackSlots`).
    pub fn set_native_track_slots(
        &self,
        publisher_id: &str,
        pc: &Arc<PeerConnectionWrapper>,
        slots: &HashMap<String, String>,
    ) {
        self.set_track_slots_internal(publisher_id, slots, Some(pc));
    }

    fn set_track_slots_internal(
        &self,
        publisher_id: &str,
        slots: &HashMap<String, String>,
        native_pc: Option<&Arc<PeerConnectionWrapper>>,
    ) {
        let native = native_pc.is_some();
        let (renegotiate, hook, refresh_recording) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(npc) = native_pc {
                let Some(cur) = st.native_peers.get(publisher_id) else {
                    return;
                };
                if !Arc::ptr_eq(&cur.pc, npc) {
                    return;
                }
                bump_wake(&cur.wake);
            }
            wake_track_readers_locked(&mut st, publisher_id);
            let before = publisher_slots_locked(&st, publisher_id);
            let prev_rec = recording_video_slot_locked(&st, publisher_id);

            let mut declared = HashMap::new();
            for (track_id, slot) in slots {
                if slot_is_video(slot).is_none() || (native && !native_slot(slot)) {
                    warn!(
                        publisher_id,
                        track_id, slot, native, "router: ignoring unknown track slot"
                    );
                    continue;
                }
                declared.insert(track_id.clone(), slot.clone());
            }

            if native {
                if declared.is_empty() {
                    st.native_slots.remove(publisher_id);
                } else {
                    st.native_slots
                        .insert(publisher_id.to_owned(), declared.clone());
                }
                if let Some(other) = st.track_slots.get_mut(publisher_id) {
                    other.retain(|_, s| !declared.values().any(|c| c == s));
                    if other.is_empty() {
                        st.track_slots.remove(publisher_id);
                    }
                }
            } else {
                if declared.is_empty() {
                    st.track_slots.remove(publisher_id);
                } else {
                    st.track_slots
                        .insert(publisher_id.to_owned(), declared.clone());
                }
                if let Some(other) = st.native_slots.get_mut(publisher_id) {
                    other.retain(|_, s| !declared.values().any(|c| c == s));
                    if other.is_empty() {
                        st.native_slots.remove(publisher_id);
                    }
                }
            }

            let after = publisher_slots_locked(&st, publisher_id);
            let (added, _) = slot_diff(&before, &after);
            let mut reneg = HashSet::new();
            if !added.is_empty() {
                let subs: Vec<String> = st.pub_tracks.keys().cloned().collect();
                for sub in subs {
                    if !st
                        .pub_tracks
                        .get(&sub)
                        .is_some_and(|m| m.contains_key(publisher_id))
                    {
                        continue;
                    }
                    for slot in &added {
                        if self.add_slot_locked(&mut st, &sub, publisher_id, slot) {
                            reneg.insert(sub.clone());
                        }
                    }
                }
            }
            let next_rec = recording_video_slot_locked(&st, publisher_id);
            let tap_id = sender_video_tap_id_locked(&st, publisher_id);
            let refresh = if prev_rec != next_rec && !tap_id.is_empty() {
                let rid = self.preferred_rid_locked(&st, &tap_id, publisher_id, next_rec);
                Some((next_rec.to_owned(), rid))
            } else {
                None
            };
            (reneg, st.on_renegotiate.clone(), refresh)
        };

        if let Some((slot, rid)) = refresh_recording {
            self.request_keyframe_with_reason(
                publisher_id,
                &slot,
                &rid,
                KeyframeRequestReason::RecordingSource,
                false,
            );
        }
        if let Some(hook) = hook {
            for sub in renegotiate {
                hook(&sub);
            }
        }
    }

    /// Resolves the slot an inbound track occupies (`router_slots.go:slotFor`).
    pub fn slot_for(&self, client_id: &str, track_id: &str, is_video: bool) -> String {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = st.track_slots.get(client_id).and_then(|m| m.get(track_id))
            && slot_is_video(slot) == Some(is_video)
        {
            return slot.clone();
        }
        default_slot(is_video).to_owned()
    }

    /// Counts subscriber output track IDs missing from `answer_sdp`
    /// (`publisher_access.go:unannouncedOutputs`).
    pub fn unannounced_outputs(&self, subscriber_id: &str, answer_sdp: &str) -> usize {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut expected: Vec<(String, String)> = Vec::new();
        if let Some(by_pub) = st.pub_tracks.get(subscriber_id) {
            for (pub_id, tracks) in by_pub {
                for slot in tracks.audio.keys() {
                    expected.push((slot_stream_id(pub_id, slot), slot_track_id(pub_id, slot)));
                }
                for slot in tracks.video.keys() {
                    expected.push((slot_stream_id(pub_id, slot), slot_track_id(pub_id, slot)));
                }
            }
        }
        unannounced_outputs(
            expected.iter().map(|(s, t)| (s.as_str(), t.as_str())),
            answer_sdp,
        )
    }

    /// Strips unauthorized output m-sections from a redelivered server offer
    /// (`publisher_access.go:sanitizeOffer`).
    pub fn sanitize_offer(&self, subscriber_id: &str, offer_sdp: &str) -> (String, bool) {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let mut allowed = HashSet::new();
        if let Some(by_pub) = st.pub_tracks.get(subscriber_id) {
            for (pub_id, tracks) in by_pub {
                for slot in tracks.audio.keys() {
                    allowed.insert(format!(
                        "{} {}",
                        slot_stream_id(pub_id, slot),
                        slot_track_id(pub_id, slot)
                    ));
                }
                for slot in tracks.video.keys() {
                    allowed.insert(format!(
                        "{} {}",
                        slot_stream_id(pub_id, slot),
                        slot_track_id(pub_id, slot)
                    ));
                }
            }
        }
        sanitize_offer(&allowed, offer_sdp)
    }

    /// Re-evaluates publisher visibility for `subscriber_id`: prunes what is no
    /// longer permitted, repairs stopped outputs and restores missing pairs
    /// (`publisher_access.go:PrepareSubscriber`).
    pub fn prepare_subscriber(&self, subscriber_id: &str) -> bool {
        let (changed, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;
            let pubs: Vec<String> = st
                .pub_tracks
                .get(subscriber_id)
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default();
            let mut changed = false;
            self.end_forbidden_watches_locked(&st);
            for pub_id in pubs {
                if !self.publisher_allowed_locked(&st, subscriber_id, &pub_id)
                    && self.remove_forbidden_locked(&mut st, subscriber_id, &pub_id)
                {
                    changed = true;
                }
            }
            changed |= self.repair_subscriber_locked(&mut st, subscriber_id);
            changed |= self.restore_subscriber_locked(&mut st, subscriber_id);
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (changed, removals)
        };
        if changed {
            self.invalidate_voice_fanouts();
        }
        flush_track_removals(removals);
        changed
    }

    /// Ends watches the permissions no longer allow, so a permission that comes
    /// back does not restart video by itself.
    fn end_forbidden_watches_locked(&self, st: &RouterState) {
        let forbidden = |subscriber: &str, publisher: &str| {
            !self.publisher_allowed_locked(st, subscriber, publisher)
        };
        // A needless writer would make final packet checks fail meanwhile.
        let any = self
            .watch_mgr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .has_active_watch(forbidden);
        if any {
            self.watch_mgr
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .end_watches(forbidden);
        }
    }

    fn remove_forbidden_locked(
        &self,
        st: &mut RouterState,
        subscriber: &str,
        publisher: &str,
    ) -> bool {
        if let Some(subs) = st.whisper_pairs.get_mut(publisher) {
            subs.remove(subscriber);
        }
        self.remove_publisher_locked(st, subscriber, publisher)
    }

    fn publisher_allowed_locked(
        &self,
        st: &RouterState,
        subscriber_id: &str,
        publisher_id: &str,
    ) -> bool {
        let echo = self.echo_scope.read().unwrap_or_else(|e| e.into_inner());
        if !echo.echo_publisher_allowed(subscriber_id, publisher_id, &st.client_chan) {
            return false;
        }
        if let Some(ref guard) = st.publisher_guard {
            let channel_id = st.client_chan.get(publisher_id).copied().unwrap_or(0);
            let subscriber_channel_id = st.client_chan.get(subscriber_id).copied().unwrap_or(0);
            if !guard(PublisherAccess {
                subscriber_id: subscriber_id.to_owned(),
                publisher_id: publisher_id.to_owned(),
                channel_id,
                subscriber_channel_id,
            }) {
                return false;
            }
        }
        true
    }

    fn prune_publishers_locked(&self, st: &mut RouterState) -> HashSet<String> {
        let mut reneg = HashSet::new();
        let pairs: Vec<(String, String)> = st
            .pub_tracks
            .iter()
            .flat_map(|(sub, pubs)| pubs.keys().map(move |p| (sub.clone(), p.clone())))
            .collect();
        self.end_forbidden_watches_locked(st);
        for (sub, pub_id) in pairs {
            if !self.publisher_allowed_locked(st, &sub, &pub_id)
                && self.remove_forbidden_locked(st, &sub, &pub_id)
            {
                reneg.insert(sub);
            }
        }
        reneg
    }

    fn add_publisher_locked(
        &self,
        st: &mut RouterState,
        subscriber_id: &str,
        publisher_id: &str,
    ) -> bool {
        if !st.pub_peers.contains_key(subscriber_id) {
            return false;
        }
        let slots = publisher_slots_locked(st, publisher_id);
        let existed = st
            .pub_tracks
            .get(subscriber_id)
            .is_some_and(|m| m.contains_key(publisher_id));
        let mut changed = false;
        for slot in slots {
            if self.add_slot_locked(st, subscriber_id, publisher_id, &slot) {
                changed = true;
            }
        }
        if !existed
            && !changed
            && let Some(by_pub) = st.pub_tracks.get_mut(subscriber_id)
        {
            by_pub.remove(publisher_id);
            if by_pub.is_empty() {
                st.pub_tracks.remove(subscriber_id);
            }
        }
        changed
    }

    fn add_slot_locked(
        &self,
        st: &mut RouterState,
        subscriber_id: &str,
        publisher_id: &str,
        slot: &str,
    ) -> bool {
        let Some(is_video) = slot_is_video(slot) else {
            return false;
        };
        let Some(pc) = st.pub_peers.get(subscriber_id).cloned() else {
            return false;
        };
        if let Some(t) = st
            .pub_tracks
            .get(subscriber_id)
            .and_then(|m| m.get(publisher_id))
        {
            let map = if is_video { &t.video } else { &t.audio };
            if map.contains_key(slot) {
                return false;
            }
        }
        if !self.publisher_allowed_locked(st, subscriber_id, publisher_id) {
            return false;
        }

        let codec = if is_video {
            self.subscriber_video_codec_locked(st, subscriber_id, publisher_id, slot)
        } else {
            RtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                sdp_fmtp_line: String::new(),
                ..RtpCodecCapability::default()
            }
        };

        let track_id = slot_track_id(publisher_id, slot);
        let stream_id = slot_stream_id(publisher_id, slot);
        let local_track = match pc.add_track(&stream_id, &track_id, is_video, codec, true) {
            Ok(t) => t,
            Err(e) => {
                warn!(
                    subscriber_id,
                    publisher_id,
                    slot,
                    error = %e,
                    "router: add output track failed"
                );
                return false;
            }
        };

        let ssrc = local_track.ssrc();
        let binding_id = pc.egress_binding_id(ssrc);
        let egress_registry = pc.egress().cloned();
        let egress = if let Some(ref reg) = egress_registry {
            let stream = Arc::new(MediaEgressStream::new(Arc::clone(reg)));
            stream.set_output_ssrc(ssrc);
            if let Err(err) = reg.bind(&binding_id, Arc::clone(&stream)) {
                warn!(
                    subscriber_id,
                    publisher_id,
                    slot,
                    ssrc,
                    binding_id,
                    error = err,
                    "router: failed to bind egress stream for output track"
                );
                local_track.close();
                pc.remove_sender(local_track.sender_id());
                return false;
            }
            Some(stream)
        } else {
            None
        };
        if is_video {
            // A watch may be waiting for this output.
            pc.schedule_video_startup(Duration::ZERO);
        }
        let pacer = Arc::clone(pc.pacer());
        let weak_track = Arc::downgrade(&local_track);
        let weak_egress = egress.as_ref().map(Arc::downgrade);
        let out_slot = slot.to_owned();
        pacer.add_stream(
            ssrc,
            PacedStreamConfig {
                binding_id: binding_id.clone(),
                twcc_id: 0,
                audio: !is_video,
                rtx_ssrc: 0,
            },
            Arc::new(move |hdr: &RtpHeader, payload: &[u8]| {
                let Some(track) = weak_track.upgrade() else {
                    return Err(WriteErrorKind::Other);
                };
                let egress = weak_egress.as_ref().and_then(std::sync::Weak::upgrade);
                let earlier = egress.as_ref().map_or(0, |e| e.failures());
                let written = if hdr.ssrc == track.ssrc() {
                    track.write_rtp_packet(&RtpPacket {
                        header: hdr.clone(),
                        payload: payload.to_vec(),
                        padding_size: hdr.padding_size,
                    })
                } else {
                    track.write_repair(hdr, payload)
                };
                written
                    .map(|()| hdr.marshal_size() + payload.len())
                    .map_err(|e| {
                        let PeerError::Send { kind, os_error } = e else {
                            return WriteErrorKind::Other;
                        };
                        let kind = send_error_kind(kind, os_error);
                        // The egress guard has already counted this packet as sent.
                        if let Some(egress) = egress
                            && egress.transport_failed(earlier, kind, !is_video, now_time())
                        {
                            warn!(slot = %out_slot, error = %e,
                                "router: media output write failed; backing off and retrying");
                        }
                        kind
                    })
            }),
        );
        let pub_slot = Arc::new(PubSlot::new(
            local_track,
            egress,
            egress_registry,
            binding_id,
            Some(pacer),
        ));
        let entry = st
            .pub_tracks
            .entry(subscriber_id.to_owned())
            .or_default()
            .entry(publisher_id.to_owned())
            .or_default();
        if is_video {
            entry.video.insert(slot.to_owned(), pub_slot);
        } else {
            entry.audio.insert(slot.to_owned(), pub_slot);
        }
        true
    }

    fn remove_slot_locked(
        &self,
        st: &mut RouterState,
        subscriber_id: &str,
        publisher_id: &str,
        slot: &str,
    ) -> bool {
        let Some(is_video) = slot_is_video(slot) else {
            return false;
        };
        let removed = st
            .pub_tracks
            .get_mut(subscriber_id)
            .and_then(|m| m.get_mut(publisher_id))
            .and_then(|t| {
                if is_video {
                    t.video.remove(slot)
                } else {
                    t.audio.remove(slot)
                }
            });
        let Some(pub_slot) = removed else {
            return false;
        };
        pub_slot.track.close();
        let pc = st.pub_peers.get(subscriber_id).cloned();
        if st.defer_track_removals {
            st.track_removals
                .push(PendingTrackRemoval { pc, slot: pub_slot });
        } else {
            pub_slot.stop_egress();
            if let Some(ref peer) = pc {
                peer.remove_sender(pub_slot.sender_id);
            }
        }
        true
    }

    fn remove_publisher_locked(
        &self,
        st: &mut RouterState,
        subscriber_id: &str,
        publisher_id: &str,
    ) -> bool {
        let Some(by_pub) = st.pub_tracks.get_mut(subscriber_id) else {
            return false;
        };
        let Some(t) = by_pub.remove(publisher_id) else {
            return false;
        };
        if by_pub.is_empty() {
            st.pub_tracks.remove(subscriber_id);
        }
        let pc = st.pub_peers.get(subscriber_id).cloned();
        for slot in t.audio.into_values().chain(t.video.into_values()) {
            slot.track.close();
            if st.defer_track_removals {
                st.track_removals.push(PendingTrackRemoval {
                    pc: pc.clone(),
                    slot,
                });
            } else {
                slot.stop_egress();
                if let Some(ref peer) = pc {
                    peer.remove_sender(slot.sender_id);
                }
            }
        }
        true
    }

    // -----------------------------------------------------------------------
    // Runtime Video Codec Admission & Subscriber Rebinding (`video_codec.go`)
    // -----------------------------------------------------------------------

    /// Validates runtime video codec admission for `(client_id, slot, rid)` and
    /// rebinds subscriber video tracks when the source switches codec
    /// (`video_codec.go:setVideoCodec`).
    pub(crate) fn set_video_codec(
        &self,
        client_id: &str,
        slot: &str,
        rid: &str,
        token: u64,
        codec: &RtpCodecCapability,
    ) -> bool {
        if codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264) && !admitted_h264_codec(codec) {
            return false;
        }
        if !codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_VP8)
            && !codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264)
            && !codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H265)
        {
            return true;
        }
        let (admitted, unchanged) = self.current_video_codec(client_id, slot, rid, token, codec);
        if unchanged {
            return admitted;
        }

        let (changed_subs, hook, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let claim_key = format!("{slot}{SLOT_SEP}{rid}");
            let token_ok = st
                .slot_claims
                .get(client_id)
                .and_then(|m| m.get(&claim_key))
                .is_some_and(|c| c.token == token);
            if !token_ok {
                return false;
            }
            if codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H265) {
                let Some(level) = admitted_h265_level(codec) else {
                    return false;
                };
                let pub_ok = self
                    .watch_mgr
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .publication_supports_h265(client_id, slot, level);
                if !pub_ok {
                    return false;
                }
            }
            let sref = VideoSourceRef {
                publisher: client_id.to_owned(),
                slot: slot.to_owned(),
            };
            if let Some(prev) = st.video_codecs.get(&sref) {
                if same_video_codec(prev, codec) {
                    return true;
                }
                if let Some(layers) = st.video_sources.get(client_id).and_then(|m| m.get(slot))
                    && layers.keys().any(|layer| layer != rid)
                {
                    return false;
                }
            }
            st.video_codecs.insert(sref, codec.clone());
            st.defer_track_removals = true;
            let subs: Vec<String> = st.pub_tracks.keys().cloned().collect();
            let mut changed = Vec::new();
            for sub in subs {
                if self.sync_subscriber_video_codec_locked(&mut st, &sub, client_id, slot) {
                    changed.push(sub);
                }
            }
            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (changed, hook, removals)
        };
        flush_track_removals(removals);
        if let Some(hook) = hook {
            for sub in changed_subs {
                hook(&sub);
            }
        }
        true
    }

    fn current_video_codec(
        &self,
        client_id: &str,
        slot: &str,
        rid: &str,
        token: u64,
        codec: &RtpCodecCapability,
    ) -> (bool, bool) {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let claim_key = format!("{slot}{SLOT_SEP}{rid}");
        let token_ok = st
            .slot_claims
            .get(client_id)
            .and_then(|m| m.get(&claim_key))
            .is_some_and(|c| c.token == token);
        if !token_ok {
            return (false, true);
        }
        let sref = VideoSourceRef {
            publisher: client_id.to_owned(),
            slot: slot.to_owned(),
        };
        let Some(prev) = st.video_codecs.get(&sref) else {
            return (false, false);
        };
        if !same_video_codec(prev, codec) {
            return (false, false);
        }
        if codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H265) {
            let Some(level) = admitted_h265_level(codec) else {
                return (false, true);
            };
            let admitted = self
                .watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .publication_supports_h265(client_id, slot, level);
            return (admitted, true);
        }
        (true, true)
    }

    fn subscriber_video_codec_locked(
        &self,
        st: &RouterState,
        subscriber: &str,
        publisher: &str,
        slot: &str,
    ) -> RtpCodecCapability {
        let fallback = RtpCodecCapability {
            mime_type: MIME_TYPE_VP8.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: String::new(),
            ..RtpCodecCapability::default()
        };
        let Some(codec) = st.video_codecs.get(&VideoSourceRef {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        }) else {
            return fallback;
        };
        if codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264) {
            if !admitted_h264_codec(codec) {
                return fallback;
            }
            let supported = self
                .watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .watch_supports_h264(subscriber, publisher, slot);
            if !supported {
                return fallback;
            }
        }
        if codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H265) {
            let Some(level) = admitted_h265_level(codec) else {
                return fallback;
            };
            let supported = self
                .watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .watch_supports_h265(subscriber, publisher, slot, level);
            if !supported {
                return fallback;
            }
        }
        codec.clone()
    }

    fn sync_subscriber_video_codec_locked(
        &self,
        st: &mut RouterState,
        subscriber: &str,
        publisher: &str,
        slot: &str,
    ) -> bool {
        if !st.pub_peers.contains_key(subscriber) {
            return false;
        }
        let current_codec = st
            .pub_tracks
            .get(subscriber)
            .and_then(|m| m.get(publisher))
            .and_then(|t| t.video.get(slot))
            .map(|s| s.track.codec().clone());
        let Some(current_codec) = current_codec else {
            return false;
        };
        let desired = self.subscriber_video_codec_locked(st, subscriber, publisher, slot);
        if same_video_codec(&current_codec, &desired) {
            return false;
        }
        self.remove_slot_locked(st, subscriber, publisher, slot);
        self.add_slot_locked(st, subscriber, publisher, slot);
        true
    }

    fn sync_subscriber_video_codec(&self, subscriber: &str, publisher: &str, slot: &str) {
        let (changed, hook, removals) = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.defer_track_removals = true;
            let changed =
                self.sync_subscriber_video_codec_locked(&mut st, subscriber, publisher, slot);
            let hook = st.on_renegotiate.clone();
            let removals = std::mem::take(&mut st.track_removals);
            st.defer_track_removals = false;
            (changed, hook, removals)
        };
        flush_track_removals(removals);
        if changed && let Some(hook) = hook {
            hook(subscriber);
        }
    }

    // -----------------------------------------------------------------------
    // Voice Forwarding & Read Loop (`router_voice_forward.go`, `router_voice_path.go`)
    // -----------------------------------------------------------------------

    /// Fans out an audio RTP packet to channel members, whisper targets, echo
    /// self-pair, and recorder taps (`router_voice_forward.go:ForwardRTP`).
    pub fn forward_rtp(&self, sender_id: &str, slot: &str, pkt: &RtpPacket) -> usize {
        let (guard, writers) = self.voice_fanout_for(sender_id, slot);
        self.forward_voice(sender_id, pkt, guard, &writers)
    }

    fn voice_fanout_for(
        &self,
        sender_id: &str,
        slot: &str,
    ) -> (Option<MediaGuard>, Vec<MediaOutput>) {
        let key = format!("{sender_id}{SLOT_SEP}{slot}");
        let Ok(st) = self.state.try_read() else {
            if let Some(cached) = self
                .voice_fanouts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&key)
                .cloned()
            {
                return cached;
            }
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let computed = self.voice_fanout_locked(&st, sender_id, slot);
            self.voice_fanouts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, computed.clone());
            return computed;
        };
        let computed = self.voice_fanout_locked(&st, sender_id, slot);
        self.voice_fanouts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, computed.clone());
        computed
    }

    fn voice_fanout_locked(
        &self,
        st: &RouterState,
        sender_id: &str,
        slot: &str,
    ) -> (Option<MediaGuard>, Vec<MediaOutput>) {
        let guard = st.media_guard.clone();
        let subs = self.target_subscribers_locked(st, sender_id, slot);
        let mut writers = Vec::with_capacity(subs.len() + 1);
        for sub in subs {
            if let Some(pub_slot) = st
                .pub_tracks
                .get(&sub)
                .and_then(|m| m.get(sender_id))
                .and_then(|t| t.audio.get(slot))
            {
                writers.push(self.media_output_locked(
                    st,
                    sender_id,
                    &sub,
                    slot,
                    false,
                    OutputTarget::Slot(Arc::clone(pub_slot)),
                ));
            }
        }
        let tap_id = sender_tap_id_locked(st, sender_id);
        if !tap_id.is_empty() {
            if let Some(scoped) = st.scoped_outputs.get(&tap_id) {
                writers.push(self.media_output_locked(
                    st,
                    sender_id,
                    &tap_id,
                    slot,
                    true,
                    OutputTarget::ScopedTap(Arc::clone(scoped)),
                ));
            } else if slot == SLOT_MIC
                && let Some(w) = st.outputs.get(&tap_id)
            {
                writers.push(self.media_output_locked(
                    st,
                    sender_id,
                    &tap_id,
                    slot,
                    true,
                    OutputTarget::Tap(Arc::clone(w)),
                ));
            }
        }
        (guard, writers)
    }

    fn forward_voice(
        &self,
        sender_id: &str,
        pkt: &RtpPacket,
        guard: Option<MediaGuard>,
        writers: &[MediaOutput],
    ) -> usize {
        let now = now_time();
        let mut sent = 0usize;
        for out in writers {
            let commit = self.media_commit(&out.delivery, guard.clone(), 0);
            match &out.target {
                OutputTarget::ScopedTap(scoped) => {
                    let c_inner = Arc::clone(&commit);
                    let res = commit(&mut || {
                        scoped.write_media(pkt, out.delivery.clone(), Arc::clone(&c_inner))
                    });
                    if res.is_ok() {
                        sent += 1;
                    }
                }
                OutputTarget::Tap(w) => {
                    let mut written = false;
                    let _ = commit(&mut || {
                        w.write_rtp(pkt)?;
                        written = true;
                        Ok(())
                    });
                    if written {
                        sent += 1;
                    }
                }
                OutputTarget::Slot(pub_slot) => {
                    if !out.delivery.tap && !watch_slot(&out.delivery.slot).is_empty() {
                        let echo_self = out.delivery.sender_id == out.delivery.recipient_id
                            && out.delivery.echo_epoch != 0;
                        let watch_ok = echo_self
                            || self
                                .watch_mgr
                                .read()
                                .unwrap_or_else(|e| e.into_inner())
                                .watch_allowed(&out.delivery);
                        if !watch_ok {
                            continue;
                        }
                    }

                    let mut admitted = false;
                    let admit_res = commit(&mut || {
                        admitted = true;
                        Ok(())
                    });
                    if admit_res.is_err() || !admitted {
                        continue;
                    }

                    let (to_send, prev_ac) = {
                        let mut ac = pub_slot.audio_mu.lock().unwrap_or_else(|e| e.into_inner());
                        let prev = ac.clone();
                        let (preferred, have_preferred) = if prev.seen
                            && (prev.epoch != out.delivery.source_epoch
                                || prev.ssrc != pkt.header.ssrc)
                        {
                            match self.source_timing.preserving_offset(
                                &out.delivery.sender_id,
                                prev.ssrc,
                                prev.timestamp_offset,
                                pkt.header.ssrc,
                                pkt.header.timestamp,
                                now,
                            ) {
                                Some(off) => (off, true),
                                None => (0, false),
                            }
                        } else {
                            (0, false)
                        };
                        let translated = ac.translate(
                            pkt,
                            out.delivery.source_epoch,
                            48_000,
                            now,
                            preferred,
                            have_preferred,
                        );
                        (translated, prev)
                    };
                    let Some(to_send) = to_send else {
                        continue;
                    };

                    let ticket = self.build_media_ticket(
                        &out.delivery,
                        guard.clone(),
                        0,
                        0,
                        "",
                        pkt.header.ssrc,
                        pkt.header.timestamp,
                    );
                    let res = pub_slot.enqueue_ticketed(&to_send, ticket, now);
                    match res {
                        Ok(true) => sent += 1,
                        Ok(false) => {
                            *pub_slot.audio_mu.lock().unwrap_or_else(|e| e.into_inner()) = prev_ac;
                        }
                        Err(e) => {
                            debug!(sender_id, error = %e, "router: dropping audio output with write error");
                        }
                    }
                }
            }
        }
        if sent > 0 {
            self.notify_forward("audio", sent);
        }
        sent
    }

    fn forget_voice_fanout(&self, sender_id: &str) {
        let mut map = self.voice_fanouts.lock().unwrap_or_else(|e| e.into_inner());
        for slot in [SLOT_MIC, SLOT_SCREEN_AUDIO] {
            map.remove(&format!("{sender_id}{SLOT_SEP}{slot}"));
        }
    }

    fn notify_forward(&self, media: &str, n: usize) {
        if let Some(obs) = self
            .voice_handlers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .on_forward
            .clone()
        {
            obs(media, n);
        }
    }

    fn allow_talk(&self, client_id: &str) -> bool {
        let gate = self
            .voice_handlers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .can_talk
            .clone();
        gate.is_none_or(|f| f(client_id))
    }

    fn allow_video(&self, client_id: &str) -> bool {
        let gate = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .can_video
            .clone();
        gate.is_none_or(|f| f(client_id))
    }

    fn speak(&self, client_id: &str, speaking: bool) {
        if let Some(cb) = self
            .voice_handlers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .on_speaking
            .clone()
        {
            cb(client_id, speaking);
        }
    }

    /// Reads incoming audio packets from `track`, evaluates talk permission,
    /// VAD, and forwards to subscribers (`router_voice_forward.go:ReadLoop`).
    pub fn read_loop(&self, client_id: &str, slot: &str, track: &dyn TrackReader, ext_id: u8) {
        self.read_loop_internal(client_id, slot, track, ext_id, None);
    }

    fn read_loop_internal(
        &self,
        client_id: &str,
        slot: &str,
        track: &dyn TrackReader,
        mut ext_id: u8,
        native: Option<Arc<PeerConnectionWrapper>>,
    ) {
        let Some((token, live)) = self.claim_slot_from(client_id, slot, track.track_id(), native)
        else {
            warn!(
                client_id,
                slot, "router: dropping audio track, slot already in use"
            );
            return;
        };

        let ingress = Arc::new(AudioIngressDiagnostic::new(token, now_time()));
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.audio_ingress.insert(
                (client_id.to_owned(), slot.to_owned()),
                Arc::clone(&ingress),
            );
        }

        if slot != SLOT_MIC {
            ext_id = 0;
        }

        let mut vad = Vad::new();
        let mut announced_speaking = false;

        while let Some(pkt) = track.read_rtp() {
            if !live.load(Ordering::Acquire) {
                break;
            }
            let now = now_time();
            ingress.observe(&pkt, now);

            let mut allowed = self.allow_talk(client_id);
            if !allowed {
                allowed = self.channel_audio_for(client_id).is_music();
            }
            if !allowed {
                if announced_speaking {
                    self.speak(client_id, false);
                    announced_speaking = false;
                }
                continue;
            }

            if ext_id != 0
                && let Some(level) = audio_level(&pkt, ext_id)
            {
                let (speaking, _) = vad.update(level, now);
                if speaking != announced_speaking {
                    self.speak(client_id, speaking);
                    announced_speaking = speaking;
                }
            }

            self.forward_rtp(client_id, slot, &pkt);
        }

        if announced_speaking {
            self.speak(client_id, false);
        }
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let key = (client_id.to_owned(), slot.to_owned());
            if st
                .audio_ingress
                .get(&key)
                .is_some_and(|cur| Arc::ptr_eq(cur, &ingress))
            {
                st.audio_ingress.remove(&key);
            }
        }
        self.release_slot(client_id, slot, token);
    }

    // -----------------------------------------------------------------------
    // Video Publications, Watches, Limits & Forwarding
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub fn publish_video_with_formats(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
        codecs: &[&str],
        hevc_level: u8,
        codec_revision: u64,
    ) -> Result<u64, VideoWatchError> {
        let res = self
            .watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .publish_video_with_formats(
                publisher,
                slot,
                generation,
                active,
                mode,
                codecs,
                hevc_level,
                codec_revision,
            );
        if res.is_ok() && !active {
            self.video_previews
                .remove_generation(publisher, slot, generation);
        }
        if res.is_ok() {
            self.invalidate_voice_fanouts();
        }
        res
    }

    pub fn publish_video(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
    ) -> Result<u64, VideoWatchError> {
        let res = self
            .watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .publish_video(publisher, slot, generation, active);
        if res.is_ok() && !active {
            self.video_previews
                .remove_generation(publisher, slot, generation);
        }
        if res.is_ok() {
            self.invalidate_voice_fanouts();
        }
        res
    }

    pub fn publish_video_with_mode(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        active: bool,
        mode: &str,
    ) -> Result<u64, VideoWatchError> {
        let res = self
            .watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .publish_video_with_mode(publisher, slot, generation, active, mode);
        if res.is_ok() && !active {
            self.video_previews
                .remove_generation(publisher, slot, generation);
        }
        if res.is_ok() {
            self.invalidate_voice_fanouts();
        }
        res
    }

    pub fn video_watch_session(&self, subscriber: &str) -> u64 {
        self.watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .video_watch_session(subscriber)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn watch_video(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        revision: u64,
        session: u64,
        active: bool,
    ) -> Result<bool, VideoWatchError> {
        self.watch_video_with_formats(
            subscriber,
            publisher,
            slot,
            generation,
            revision,
            session,
            active,
            &[],
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn watch_video_with_formats(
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
    ) -> Result<bool, VideoWatchError> {
        let started = self
            .watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .watch_video_with_formats(
                subscriber, publisher, slot, generation, revision, session, active, codecs,
                hevc_level,
            )?;
        self.invalidate_voice_fanouts();
        self.sync_subscriber_video_codec(subscriber, publisher, slot);
        if started {
            let pref = self
                .watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .stream_layer_pref(subscriber, publisher, slot);
            self.request_keyframe_with_reason(
                publisher,
                slot,
                &pref,
                KeyframeRequestReason::ConsumerStart,
                true,
            );
            // That request or its keyframe can be lost, and a still picture
            // sends nothing that would ask again.
            self.flush_watch_startup_for(subscriber);
        }
        Ok(started)
    }

    pub fn video_publications(&self, subscriber: &str) -> Vec<VideoPublication> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        self.watch_mgr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .recorded_video_publications(subscriber, |publisher, slot| {
                self.video_recording_consumer_locked(&st, publisher, slot)
            })
    }

    pub fn revoke_video(&self, publisher: &str, slot: &str) {
        self.watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .revoke_video(publisher, slot);
        self.video_previews.remove(publisher, slot);
        self.invalidate_voice_fanouts();
    }

    pub fn video_watch_pairs(&self, client_id: &str) -> VideoWatchPairs {
        self.watch_mgr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .video_watch_pairs(client_id)
    }

    pub(crate) fn lock_video_policy_with_cancel(
        &self,
        cancel: Option<&CancelFlag>,
        deadline: Option<Instant>,
    ) -> Result<ContextWriteGuard<'_>, LockError> {
        self.video_limits.lock_policy_with_cancel(cancel, deadline)
    }

    pub(crate) fn set_video_limits_with_policy_guard(
        &self,
        guard: &ContextWriteGuard<'_>,
        bits_per_second: i64,
        bounds: VideoBounds,
    ) -> Result<(), String> {
        self.video_limits
            .set_video_limits_locked(guard, bits_per_second, bounds)?;
        let e2ee = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .media_policy
            .e2ee;
        self.watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_video_policy(bounds, e2ee);
        Ok(())
    }

    pub fn set_video_limits(
        &self,
        bits_per_second: i64,
        bounds: VideoBounds,
    ) -> Result<(), String> {
        self.video_limits
            .set_video_limits(bits_per_second, bounds)?;
        let e2ee = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .media_policy
            .e2ee;
        self.watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_video_policy(bounds, e2ee);
        Ok(())
    }

    pub fn set_video_bitrate_limit(&self, bits_per_second: i64) -> Result<(), String> {
        self.video_limits.set_video_bitrate_limit(bits_per_second)
    }

    pub fn video_limits(&self) -> (i64, VideoPolicySnapshot) {
        (
            self.video_limits.bitrate_limit(),
            self.video_limits.policy_snapshot(),
        )
    }

    pub fn video_previews(&self) -> &VideoPreviewCache {
        &self.video_previews
    }

    /// Stores a preview of an active screen share (`video_preview.go:SetVideoPreview`).
    pub fn set_video_preview(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        jpeg: &[u8],
    ) -> Result<(), VideoPreviewError> {
        let active = |publisher: &str, slot: &str, generation: u64| {
            self.watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .publication_current(publisher, slot, generation)
        };
        let now = now_time();
        self.video_previews
            .set_video_preview(publisher, slot, generation, jpeg, now, active)?;
        self.set_video_preview_timestamp_ms(
            publisher,
            slot,
            generation,
            crate::rtp::unix_milli(now),
        );
        // The stream may have ended after the last check inside the cache.
        if !active(publisher, slot, generation) {
            self.video_previews
                .remove_generation(publisher, slot, generation);
            return Err(VideoPreviewError::PublicationUnavailable);
        }
        Ok(())
    }

    /// Publishes the capture timestamp for a committed screen-share preview so
    /// `video_publications` advertises a nonzero `preview_at` to viewers, only
    /// while the publication still matches `generation`.
    pub fn set_video_preview_timestamp_ms(
        &self,
        publisher: &str,
        slot: &str,
        generation: u64,
        captured_ms: i64,
    ) {
        self.watch_mgr
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .set_preview_timestamp_ms(publisher, slot, generation, captured_ms);
    }

    pub fn source_timing(&self) -> &SourceTimingTable {
        &self.source_timing
    }

    /// Sets subscriber's preferred simulcast quality (`"high"`, `"mid"`, `"low"`)
    /// (`router_video_forward.go:SetVideoQuality`).
    pub fn set_video_quality(&self, client_id: &str, quality: &str) -> Result<(), String> {
        let rid = quality_to_rid(quality)
            .ok_or_else(|| format!("invalid video quality {quality:?} (want high, mid, or low)"))?;
        let now = now_time();
        let targets: Vec<VideoSourceRef> = {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            st.layer_prefs.insert(client_id.to_owned(), rid.to_owned());
            self.watch_mgr
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .set_layer_pref(client_id, rid);
            let mut list = Vec::new();
            if let Some(by_pub) = st.pub_tracks.get(client_id) {
                for (pub_id, tracks) in by_pub {
                    for (slot, output) in &tracks.video {
                        if self.active_watch_locked(client_id, pub_id, slot) {
                            let backlog = output.video_backlog_ns();
                            let allow = output
                                .video_mu
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .keyframe_gate
                                .allow(now, backlog);
                            if allow {
                                list.push(VideoSourceRef {
                                    publisher: pub_id.clone(),
                                    slot: slot.clone(),
                                });
                            }
                        }
                    }
                }
            }
            list
        };
        for target in targets {
            self.request_keyframe_with_reason(
                &target.publisher,
                &target.slot,
                rid,
                KeyframeRequestReason::QualityChange,
                false,
            );
        }
        Ok(())
    }

    /// Sets a subscriber's quality preference for one watched video stream
    /// (`video_quality.go:SetStreamVideoQuality`).
    pub fn set_stream_video_quality(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        quality: &str,
    ) -> Result<(), String> {
        if quality_to_rid(quality).is_none() && quality != "default" {
            return Err(VideoWatchError::InvalidQuality(quality.to_owned()).to_string());
        }
        if (slot != SLOT_CAM && slot != SLOT_SCREEN) || generation == 0 || session == 0 {
            return Err(VideoWatchError::WatchStaleOrUnavailable.to_string());
        }
        let keyframe_rid = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let channel = st.client_chan.get(subscriber).copied().unwrap_or(0);
            if channel <= 0
                || channel != st.client_chan.get(publisher).copied().unwrap_or(0)
                || !self.publisher_allowed_locked(&st, subscriber, publisher)
            {
                return Err(VideoWatchError::WatchStaleOrUnavailable.to_string());
            }
            let mut wm = self.watch_mgr.write().unwrap_or_else(|e| e.into_inner());
            wm.set_stream_video_quality(subscriber, publisher, slot, generation, session, quality)
                .map_err(|e| e.to_string())?
        };
        if let Some(rid) = keyframe_rid {
            self.request_keyframe_with_reason(
                publisher,
                slot,
                &rid,
                KeyframeRequestReason::QualityChange,
                false,
            );
        }
        Ok(())
    }

    /// Fans out a single video RTP packet (`router_video_forward.go:ForwardVideo`).
    pub fn forward_video(&self, sender_id: &str, slot: &str, rid: &str, pkt: &RtpPacket) -> usize {
        self.forward_video_internal(
            sender_id,
            slot,
            rid,
            pkt,
            now_time(),
            self.video_limits.policy_snapshot(),
            false,
            MIME_TYPE_VP8,
            false,
            None,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_video_internal(
        &self,
        sender_id: &str,
        slot: &str,
        rid: &str,
        pkt: &RtpPacket,
        now: Time,
        policy: VideoPolicySnapshot,
        inspected: bool,
        mime: &str,
        frame_start: bool,
        source: Option<&SlotClaim>,
        hevc_unit: Option<&[RtpPacket]>,
    ) -> usize {
        if let Some(src) = source
            && !src.live.load(Ordering::Acquire)
        {
            return 0;
        }
        if !policy.bounds.is_zero() && !inspected {
            return 0;
        }
        let joined = self.channel_of(sender_id).is_some();
        if !self
            .video_limits
            .allow_video_packet(sender_id, joined, pkt.marshal_size() as i64, now)
        {
            return 0;
        }
        self.mark_video_seen(sender_id, slot, rid, pkt, now);

        let (guard, accepted) = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            if let Some(src) = source {
                let claim_key = format!("{slot}{SLOT_SEP}{rid}");
                let matches = st
                    .slot_claims
                    .get(sender_id)
                    .and_then(|m| m.get(&claim_key))
                    .is_some_and(|c| c.token == src.token);
                if !matches {
                    return 0;
                }
            }
            let guard = st.media_guard.clone();
            let subs = self.target_subscribers_locked(&st, sender_id, slot);
            let mut list = Vec::with_capacity(subs.len() + 1);
            for sub in subs {
                if !self.accept_layer_locked(&st, &sub, sender_id, slot, rid) {
                    continue;
                }
                if let Some(pub_slot) = st
                    .pub_tracks
                    .get(&sub)
                    .and_then(|m| m.get(sender_id))
                    .and_then(|t| t.video.get(slot))
                    && pub_slot.track.codec().mime_type.eq_ignore_ascii_case(mime)
                {
                    let mut out = self.media_output_locked(
                        &st,
                        sender_id,
                        &sub,
                        slot,
                        false,
                        OutputTarget::Slot(Arc::clone(pub_slot)),
                    );
                    if let Some(src) = source {
                        out.delivery.source_epoch = src.token;
                        out.delivery.source_live = Some(Arc::clone(&src.live));
                    }
                    list.push(out);
                }
            }
            let tap_id = sender_video_tap_id_locked(&st, sender_id);
            if !tap_id.is_empty() && self.accept_layer_locked(&st, &tap_id, sender_id, slot, rid) {
                let target = if let Some(scoped) = st.scoped_video_outputs.get(&tap_id) {
                    Some(OutputTarget::ScopedTap(Arc::clone(scoped)))
                } else if slot == recording_video_slot_locked(&st, sender_id) {
                    st.video_outputs
                        .get(&tap_id)
                        .map(|w| OutputTarget::Tap(Arc::clone(w)))
                } else {
                    None
                };
                if let Some(target) = target {
                    let mut out =
                        self.media_output_locked(&st, sender_id, &tap_id, slot, true, target);
                    out.delivery.codec = mime.to_owned();
                    if let Some(src) = source {
                        out.delivery.source_epoch = src.token;
                        out.delivery.source_live = Some(Arc::clone(&src.live));
                    }
                    list.push(out);
                }
            }
            (guard, list)
        };

        let mut sent = 0usize;
        for out in accepted {
            let commit = self.media_commit(&out.delivery, guard.clone(), policy.revision);
            match &out.target {
                OutputTarget::ScopedTap(scoped) => {
                    let c_inner = Arc::clone(&commit);
                    let res = commit(&mut || {
                        scoped.write_media(pkt, out.delivery.clone(), Arc::clone(&c_inner))
                    });
                    if res.is_ok() {
                        sent += 1;
                    }
                }
                OutputTarget::Tap(w) => {
                    let mut written = false;
                    let _ = commit(&mut || {
                        w.write_rtp(pkt)?;
                        written = true;
                        Ok(())
                    });
                    if written {
                        sent += 1;
                    }
                }
                OutputTarget::Slot(pub_slot) => {
                    let watch_ok = self
                        .watch_mgr
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .watch_allowed(&out.delivery);
                    let echo_self = out.delivery.sender_id == out.delivery.recipient_id
                        && out.delivery.echo_epoch != 0;
                    if !watch_ok && !echo_self {
                        continue;
                    }

                    let admit_commit =
                        self.media_admit(&out.delivery, guard.clone(), policy.revision);

                    // Collect translated GOP keyframe, queued backfill, and live
                    // packets under pub_slot.video_mu, then release video_mu
                    // BEFORE executing commit / write / keyframe requests (H3).
                    struct PreparedVideoWrite {
                        prev_continuity: VideoContinuity,
                        prev_epoch: u64,
                        prev_h265_unit_id: Option<(u32, u32, u16)>,
                        prev_source: u32,
                        epoch_now: u64,
                        was_initial: bool,
                        gop_started: bool,
                        gop_advanced: bool,
                        keyframe_pkts: Vec<(RtpPacket, u32, u32)>,
                        backfill_pkts: Vec<(RtpPacket, BackfillMeta)>,
                        live_pkt: Option<RtpPacket>,
                        request_await_keyframe: bool,
                        request_viewer_feedback: bool,
                        defer_viewer_feedback: bool,
                    }

                    let prep: Option<PreparedVideoWrite> = {
                        let mut vstate =
                            pub_slot.video_mu.lock().unwrap_or_else(|e| e.into_inner());
                        let prev_continuity = vstate.continuity.clone();
                        let prev_epoch = vstate.watch_epoch;
                        let prev_h265_unit_id = vstate.h265_unit_id;
                        let prev_source = pub_slot.video_source.load(Ordering::Acquire);

                        if out.delivery.watch_epoch != 0 {
                            if out.delivery.watch_epoch < vstate.watch_epoch {
                                continue;
                            }
                            if out.delivery.watch_epoch != vstate.watch_epoch {
                                vstate.watch_epoch = out.delivery.watch_epoch;
                                vstate.continuity.begin_epoch();
                                vstate.h265_unit_id = None;
                            }
                        }

                        // Try GOP cache injection via inject_gop (M1).
                        let mut keyframe_pkts: Vec<(RtpPacket, u32, u32)> = Vec::new();
                        let mut gop_started = false;
                        let mut gop_advanced = false;
                        let mut request_viewer_feedback = false;
                        let mut defer_viewer_feedback = false;
                        let mut cache_hit = false;

                        if let Some(src) = source
                            && let Some(ref cache) = src.gop
                            && !frame_start
                            && !is_video_padding(pkt)
                            && gop_cacheable(mime)
                        {
                            let awaiting = !vstate.continuity.seen
                                || vstate.continuity.pending_epoch
                                || vstate.continuity.ssrc != pkt.header.ssrc;
                            if (awaiting || pub_slot.gop_refill.is_pending())
                                && let Some(units) = cache.snapshot_before(now, pkt, mime)
                            {
                                let mut staged_backfill: Vec<(RtpPacket, u32, u32)> = Vec::new();
                                let outcome = inject_gop(
                                    &mut vstate.continuity,
                                    Some(self.source_timing.as_ref()),
                                    sender_id,
                                    mime,
                                    &units,
                                    now,
                                    |bytes| Some(pub_slot.video_drain_ns(bytes)),
                                    |p, src_ssrc, src_ts| {
                                        keyframe_pkts.push((p, src_ssrc, src_ts));
                                        true
                                    },
                                    |p, src_ssrc, src_ts| {
                                        staged_backfill.push((p, src_ssrc, src_ts));
                                    },
                                );
                                gop_started = outcome.started;
                                gop_advanced = outcome.advanced;
                                if gop_started {
                                    vstate.h265_unit_id = None;
                                    for (bp, src_ssrc, src_ts) in staged_backfill {
                                        let meta = BackfillMeta {
                                            delivery: out.delivery.clone(),
                                            guard: guard.clone(),
                                            policy_revision: policy.revision,
                                            rid: rid.to_owned(),
                                            source_ssrc: src_ssrc,
                                            source_ts: src_ts,
                                        };
                                        let _ = vstate.backfill.push(bp, meta);
                                    }
                                    pub_slot.gop_refill.mark_refilled(now);
                                    cache_hit = true;
                                } else if pub_slot.gop_refill.is_pending() {
                                    pub_slot.gop_refill.clear_pending();
                                    let backlog = pub_slot.video_backlog_ns();
                                    if vstate.keyframe_gate.allow(now, backlog) {
                                        request_viewer_feedback = true;
                                    } else {
                                        defer_viewer_feedback = true;
                                    }
                                }
                            }
                        }

                        // Preserve capture-time RTP->NTP mapping across SSRC/epoch switches.
                        vstate.continuity.preferred_offset_ok = false;
                        if vstate.continuity.seen
                            && (vstate.continuity.ssrc != pkt.header.ssrc
                                || vstate.continuity.pending_epoch)
                            && let Some(off) = self.source_timing.preserving_offset(
                                sender_id,
                                vstate.continuity.ssrc,
                                vstate.continuity.timestamp_offset,
                                pkt.header.ssrc,
                                pkt.header.timestamp,
                                now,
                            )
                        {
                            vstate.continuity.preferred_offset = off;
                            vstate.continuity.preferred_offset_ok = true;
                        }

                        // Translate live packet with per-unit H.265 tracking (C2).
                        let mut intentional_drop = false;
                        let mut needs_keyframe = false;
                        let translated = if mime.eq_ignore_ascii_case(MIME_TYPE_H265) {
                            match hevc_unit.filter(|u| !u.is_empty()) {
                                None => None,
                                Some(unit) => {
                                    let first = &unit[0];
                                    let unit_key = (
                                        first.header.ssrc,
                                        first.header.timestamp,
                                        first.header.sequence_number,
                                    );
                                    let is_first_pkt = pkt.header.ssrc == first.header.ssrc
                                        && pkt.header.timestamp == first.header.timestamp
                                        && pkt.header.sequence_number
                                            == first.header.sequence_number;
                                    if vstate.h265_unit_id != Some(unit_key) {
                                        let fresh = !vstate.continuity.seen
                                            || vstate.continuity.pending_epoch
                                            || vstate.continuity.ssrc != pkt.header.ssrc;
                                        let allowed =
                                            vstate.continuity.begin_h265_frame(unit, frame_start);
                                        vstate.continuity.h265_drop_unit = !allowed && !fresh;
                                        if !vstate.continuity.h265_drop_unit && !is_first_pkt {
                                            needs_keyframe = true;
                                            None
                                        } else {
                                            vstate.h265_unit_id = Some(unit_key);
                                            if vstate.continuity.h265_drop_unit {
                                                intentional_drop = true;
                                                None
                                            } else {
                                                vstate.continuity.translate_h265(
                                                    pkt,
                                                    now,
                                                    frame_start,
                                                )
                                            }
                                        }
                                    } else if vstate.continuity.h265_drop_unit {
                                        intentional_drop = true;
                                        None
                                    } else {
                                        vstate.continuity.translate_h265(pkt, now, frame_start)
                                    }
                                }
                            }
                        } else if mime.eq_ignore_ascii_case(MIME_TYPE_H264) {
                            vstate.continuity.translate_h264(pkt, now, frame_start)
                        } else {
                            vstate.continuity.translate(pkt, now)
                        };
                        vstate.continuity.preferred_offset_ok = false;

                        if translated.is_none() {
                            if !intentional_drop && !gop_advanced {
                                vstate.continuity = prev_continuity;
                                vstate.watch_epoch = prev_epoch;
                                vstate.h265_unit_id = prev_h265_unit_id;
                                pub_slot.video_source.store(prev_source, Ordering::Release);
                            }
                            let want_kf = (needs_keyframe || !intentional_drop)
                                && !cache_hit
                                && !is_video_padding(pkt)
                                && out.delivery.watch_epoch != 0;
                            if want_kf || request_viewer_feedback || defer_viewer_feedback {
                                Some(PreparedVideoWrite {
                                    prev_continuity: VideoContinuity::default(),
                                    prev_epoch,
                                    prev_h265_unit_id,
                                    prev_source,
                                    epoch_now: vstate.watch_epoch,
                                    was_initial: false,
                                    gop_started,
                                    gop_advanced,
                                    keyframe_pkts,
                                    backfill_pkts: Vec::new(),
                                    live_pkt: None,
                                    request_await_keyframe: want_kf,
                                    request_viewer_feedback,
                                    defer_viewer_feedback,
                                })
                            } else {
                                None
                            }
                        } else {
                            if frame_start {
                                pub_slot.gop_refill.clear_pending();
                            }
                            pub_slot
                                .video_source
                                .store(pkt.header.ssrc, Ordering::Release);
                            let mut backfill_pkts = Vec::new();
                            while let Some(bp) = vstate.backfill.pop() {
                                backfill_pkts.push((bp.packet, bp.meta));
                            }
                            let epoch_now = vstate.watch_epoch;
                            let was_initial = !prev_continuity.seen
                                || prev_continuity.pending_epoch
                                || prev_epoch != epoch_now;
                            Some(PreparedVideoWrite {
                                prev_continuity,
                                prev_epoch,
                                prev_h265_unit_id,
                                prev_source,
                                epoch_now,
                                was_initial,
                                gop_started,
                                gop_advanced,
                                keyframe_pkts,
                                backfill_pkts,
                                live_pkt: translated,
                                request_await_keyframe: false,
                                request_viewer_feedback,
                                defer_viewer_feedback,
                            })
                        }
                    }; // pub_slot.video_mu dropped here!

                    let Some(prep) = prep else {
                        continue;
                    };

                    if prep.defer_viewer_feedback {
                        self.record_deferred_keyframe(sender_id, slot, rid);
                    }
                    if prep.request_viewer_feedback {
                        self.request_keyframe_with_reason(
                            sender_id,
                            slot,
                            rid,
                            KeyframeRequestReason::ViewerFeedback,
                            true,
                        );
                    }
                    if prep.request_await_keyframe {
                        self.request_keyframe_with_reason(
                            sender_id,
                            slot,
                            rid,
                            KeyframeRequestReason::AwaitKeyframe,
                            true,
                        );
                    }

                    // 1. Write GOP cache unit-0 keyframe packets (unlocked).
                    let mut gop_any_written = false;
                    let mut gop_failed_first = false;
                    for (idx, (kp, src_ssrc, src_ts)) in prep.keyframe_pkts.iter().enumerate() {
                        let mut admitted = false;
                        let _ = admit_commit(&mut || {
                            admitted = true;
                            Ok(())
                        });
                        let ok = if admitted {
                            let ticket = self.build_media_ticket(
                                &out.delivery,
                                guard.clone(),
                                policy.revision,
                                src_ssrc.to_owned(),
                                rid,
                                *src_ssrc,
                                *src_ts,
                            );
                            self.start_video_probe(pub_slot, kp, &out.delivery, now);
                            pub_slot.enqueue_ticketed(kp, ticket, now).unwrap_or(false)
                        } else {
                            false
                        };
                        if ok {
                            gop_any_written = true;
                        } else {
                            if idx == 0 {
                                gop_failed_first = true;
                            }
                            break;
                        }
                    }

                    if gop_failed_first {
                        let mut vstate =
                            pub_slot.video_mu.lock().unwrap_or_else(|e| e.into_inner());
                        vstate.continuity = prep.prev_continuity;
                        vstate.watch_epoch = prep.prev_epoch;
                        vstate.h265_unit_id = prep.prev_h265_unit_id;
                        vstate.backfill = GopBackfillQueue::new();
                        pub_slot
                            .video_source
                            .store(prep.prev_source, Ordering::Release);
                        continue;
                    }

                    if prep.gop_started && gop_any_written && prep.was_initial {
                        pub_slot
                            .video_startup_epoch
                            .store(prep.epoch_now, Ordering::Release);
                    }

                    // 2. Drain queued GOP backfill packets (unlocked).
                    for (bp, meta) in &prep.backfill_pkts {
                        let b_commit = self.media_admit(
                            &meta.delivery,
                            meta.guard.clone(),
                            meta.policy_revision,
                        );
                        let mut admitted = false;
                        let _ = b_commit(&mut || {
                            admitted = true;
                            Ok(())
                        });
                        if admitted {
                            let ticket = self.build_media_ticket(
                                &meta.delivery,
                                meta.guard.clone(),
                                meta.policy_revision,
                                meta.source_ssrc,
                                &meta.rid,
                                meta.source_ssrc,
                                meta.source_ts,
                            );
                            self.start_video_probe(pub_slot, bp, &meta.delivery, now);
                            let _ = pub_slot.enqueue_ticketed(bp, ticket, now);
                        }
                    }

                    // 3. Write live translated packet (unlocked) with M1 rollback on failure/decline.
                    let Some(to_send) = prep.live_pkt else {
                        continue;
                    };
                    let mut admitted = false;
                    let admit_res = admit_commit(&mut || {
                        admitted = true;
                        Ok(())
                    });
                    let write_res = if admit_res.is_ok() && admitted {
                        let ticket = self.build_media_ticket(
                            &out.delivery,
                            guard.clone(),
                            policy.revision,
                            pkt.header.ssrc,
                            rid,
                            pkt.header.ssrc,
                            pkt.header.timestamp,
                        );
                        self.start_video_probe(pub_slot, &to_send, &out.delivery, now);
                        pub_slot.enqueue_ticketed(&to_send, ticket, now)
                    } else {
                        Ok(false)
                    };

                    match write_res {
                        Ok(true) => {
                            if prep.was_initial {
                                pub_slot
                                    .video_startup_epoch
                                    .store(prep.epoch_now, Ordering::Release);
                            }
                            sent += 1;
                        }
                        Ok(false) => {
                            if !gop_any_written && !prep.gop_advanced {
                                let mut vstate =
                                    pub_slot.video_mu.lock().unwrap_or_else(|e| e.into_inner());
                                vstate.continuity = prep.prev_continuity;
                                vstate.watch_epoch = prep.prev_epoch;
                                vstate.h265_unit_id = prep.prev_h265_unit_id;
                                pub_slot
                                    .video_source
                                    .store(prep.prev_source, Ordering::Release);
                            }
                        }
                        Err(e) => {
                            if !gop_any_written && !prep.gop_advanced {
                                let mut vstate =
                                    pub_slot.video_mu.lock().unwrap_or_else(|e| e.into_inner());
                                vstate.continuity = prep.prev_continuity;
                                vstate.watch_epoch = prep.prev_epoch;
                                vstate.h265_unit_id = prep.prev_h265_unit_id;
                                pub_slot
                                    .video_source
                                    .store(prep.prev_source, Ordering::Release);
                            }
                            debug!(sender_id, error = %e, "router: dropping video output with write error");
                        }
                    }
                }
            }
        }
        if sent > 0 {
            self.notify_forward("video", sent);
        }
        sent
    }

    /// Reads incoming video packets from `track` through reorder/dispatch/bounds/GOP
    /// pipeline (`router_video_read.go:ReadVideoLoop`).
    pub fn read_video_loop(
        self: &Arc<Self>,
        client_id: &str,
        slot: &str,
        track: &dyn VideoTrackReader,
    ) {
        self.read_video_loop_internal(client_id, slot, track, None);
    }

    fn read_video_loop_internal(
        self: &Arc<Self>,
        client_id: &str,
        slot: &str,
        track: &dyn VideoTrackReader,
        native: Option<Arc<PeerConnectionWrapper>>,
    ) {
        let encrypted = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .media_policy
            .e2ee;
        let policy = self.video_limits.policy_snapshot();
        if !policy.bounds.is_zero() {
            let mime = track.codec().capability.mime_type;
            if !mime.eq_ignore_ascii_case(MIME_TYPE_VP8)
                && (!encrypted || !mime.eq_ignore_ascii_case(MIME_TYPE_H264))
            {
                return;
            }
        }
        let admission_wait = *self
            .video_admission_wait
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut allowed = self.allow_video(client_id);
        let admission_deadline = Instant::now() + admission_wait;
        while !allowed && Instant::now() < admission_deadline {
            thread::sleep(Duration::from_millis(25));
            allowed = self.allow_video(client_id);
        }
        if !allowed {
            info!(client_id, "router: video publish denied");
            return;
        }

        let rid = track.rid().to_owned();
        let ssrc = track.ssrc();
        let claim_key = format!("{slot}{SLOT_SEP}{rid}");
        let Some((token, live)) =
            self.claim_slot_from(client_id, &claim_key, track.track_id(), native.clone())
        else {
            warn!(
                client_id,
                slot, rid, "router: dropping video track, slot layer already in use"
            );
            return;
        };

        let gop = if !encrypted {
            Some(Arc::new(GopCache::new()))
        } else {
            None
        };
        let ingress_key = VideoIngressKey {
            publisher: client_id.to_owned(),
            slot: slot.to_owned(),
            rid: rid.clone(),
        };
        let ingress = if diagnostic_video_rid(&rid) {
            Some(Arc::new(VideoIngressDiagnostic::new(ssrc, now_time())))
        } else {
            None
        };

        let owned_source = SlotClaim {
            live: Arc::clone(&live),
            token,
            track_id: track.track_id().to_owned(),
            gop: gop.clone(),
            native,
        };

        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            if let Some(claim) = st
                .slot_claims
                .get_mut(client_id)
                .and_then(|m| m.get_mut(&claim_key))
            {
                if claim.token != token {
                    return;
                }
                claim.gop = gop.clone();
            } else {
                return;
            }
            if let Some(ref cache) = gop {
                st.gop_caches.insert(ingress_key.clone(), Arc::clone(cache));
            }
            st.video_sources
                .entry(client_id.to_owned())
                .or_default()
                .entry(slot.to_owned())
                .or_default()
                .insert(rid.clone(), ssrc);
            if let Some(ref diag) = ingress {
                st.video_ingress
                    .insert(ingress_key.clone(), Arc::clone(diag));
            }
            st.video_seen
                .entry(VideoSourceRef {
                    publisher: client_id.to_owned(),
                    slot: slot.to_owned(),
                })
                .or_default()
                .insert(rid.clone(), now_time());
        }

        struct VideoReadPipeline {
            dimensions: Vp8BoundsInspector,
            encrypted_dimensions: H264BoundsInspector,
            dispatch_vp8: Vp8BoundsInspector,
            dispatch_recovery: bool,
            bounds_rev: u64,
            h264_frame: H264ForwardFrame,
            h264_recovery_pending: bool,
            h265_frame: H265ForwardFrame,
            h265_recovery_pending: bool,
            last_admitted_codec: Option<RtpCodecCapability>,
            discard_recovery_count: Arc<AtomicU64>,
        }

        let mut h264_frame = H264ForwardFrame::new(encrypted);
        if let Some(ref diag) = ingress {
            let diag_reject = Arc::clone(diag);
            h264_frame = h264_frame.with_on_reject(move |reason, mask| {
                diag_reject.reject_h264(reason, mask);
            });
        }

        let discard_recovery_count = Arc::new(AtomicU64::new(0));
        let pipeline = Arc::new(Mutex::new(VideoReadPipeline {
            dimensions: Vp8BoundsInspector::new(policy.bounds),
            encrypted_dimensions: H264BoundsInspector::new(policy.bounds, true),
            dispatch_vp8: Vp8BoundsInspector::new(VideoBounds {
                width: 16383,
                height: 16383,
            }),
            dispatch_recovery: false,
            bounds_rev: policy.bounds_revision,
            h264_frame,
            h264_recovery_pending: false,
            h265_frame: H265ForwardFrame::new(),
            h265_recovery_pending: false,
            last_admitted_codec: None,
            discard_recovery_count: Arc::clone(&discard_recovery_count),
        }));

        let repair_peer: Option<Arc<PeerConnectionWrapper>> = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            owned_source
                .native
                .clone()
                .or_else(|| st.pub_peers.get(client_id).cloned())
        };

        let mut reorder = VideoReorder::new();
        let dispatch_live = Arc::clone(&live);
        let emit_router = Arc::clone(self);
        let emit_live = Arc::clone(&live);
        let emit_client = client_id.to_owned();
        let emit_slot = slot.to_owned();
        let emit_rid = rid.clone();
        let emit_gop = gop.clone();
        let emit_source = owned_source.clone();
        let emit_pipe = Arc::clone(&pipeline);

        let dispatch = Arc::new(VideoIngressDispatch::new(
            Arc::new(move || dispatch_live.load(Ordering::Acquire)),
            Arc::new(
                move |pkt: RtpPacket,
                      codec: RtpCodecCapability,
                      enqueued_at: Time,
                      discontinuity: bool| {
                    let mut st = emit_pipe.lock().unwrap_or_else(|e| e.into_inner());
                    if discontinuity {
                        st.h264_frame.abort_discontinuity();
                        st.h265_frame.abort_discontinuity();
                        let bounds_now = emit_router.video_limits.policy_snapshot().bounds;
                        st.dimensions = Vp8BoundsInspector::new(bounds_now);
                        st.encrypted_dimensions = H264BoundsInspector::new(bounds_now, true);
                        st.dispatch_vp8 = Vp8BoundsInspector::new(VideoBounds {
                            width: 16383,
                            height: 16383,
                        });
                        st.dispatch_recovery = true;
                        if let Some(ref c) = emit_gop {
                            c.invalidate();
                        }
                    }
                    if !emit_live.load(Ordering::Acquire) || !emit_router.allow_video(&emit_client)
                    {
                        return;
                    }
                    let cur_policy = emit_router.video_limits.policy_snapshot();
                    if st.bounds_rev != cur_policy.bounds_revision {
                        st.bounds_rev = cur_policy.bounds_revision;
                        st.dimensions = Vp8BoundsInspector::new(cur_policy.bounds);
                        st.encrypted_dimensions = H264BoundsInspector::new(cur_policy.bounds, true);
                        st.h264_frame.reset_keep_hook();
                        st.h265_frame = H265ForwardFrame::new();
                    }
                    let mime = codec.mime_type.as_str();
                    if !cur_policy.bounds.is_zero()
                        && (!encrypted || !mime.eq_ignore_ascii_case(MIME_TYPE_H264))
                    {
                        if !mime.eq_ignore_ascii_case(MIME_TYPE_VP8) {
                            return;
                        }
                        if st.dimensions.stale(&pkt) {
                            return;
                        }
                        if !st.dimensions.accept(&pkt) {
                            drop(st);
                            emit_router.request_keyframe_with_reason(
                                &emit_client,
                                &emit_slot,
                                &emit_rid,
                                KeyframeRequestReason::Vp8Bounds,
                                true,
                            );
                            return;
                        }
                    }
                    if !emit_router.set_video_codec(
                        &emit_client,
                        &emit_slot,
                        &emit_rid,
                        token,
                        &codec,
                    ) {
                        st.h264_frame
                            .quarantine(pkt.header.ssrc, pkt.header.timestamp);
                        st.h264_recovery_pending = true;
                        st.h265_frame
                            .quarantine(pkt.header.ssrc, pkt.header.timestamp);
                        st.h265_recovery_pending = true;
                        if let Some(ref c) = emit_gop {
                            c.invalidate();
                        }
                        return;
                    }
                    if let Some(ref prev) = st.last_admitted_codec
                        && !same_video_codec(prev, &codec)
                    {
                        if let Some(ref c) = emit_gop {
                            c.invalidate();
                        }
                        st.h264_frame.reset_on_codec_change();
                        st.h265_frame.reset_on_codec_change();
                        st.h264_recovery_pending = true;
                        st.h265_recovery_pending = true;
                    }
                    st.last_admitted_codec = Some(codec.clone());

                    if mime.eq_ignore_ascii_case(MIME_TYPE_H265) {
                        st.h264_frame.reset_keep_hook();
                        st.h264_recovery_pending = false;
                        let mut res = st.h265_frame.push(&pkt, enqueued_at);
                        if st.dispatch_recovery && !res.packets.is_empty() {
                            if !res.keyframe {
                                st.discard_recovery_count
                                    .fetch_add(res.packets.len() as u64, Ordering::Relaxed);
                                drop(st);
                                if let Some(ref c) = emit_gop {
                                    c.invalidate();
                                }
                                if !is_video_padding(&pkt) {
                                    emit_router.request_keyframe_with_reason(
                                        &emit_client,
                                        &emit_slot,
                                        &emit_rid,
                                        KeyframeRequestReason::H265Assembly,
                                        true,
                                    );
                                }
                                return;
                            }
                            st.dispatch_recovery = false;
                        }
                        if st.h265_recovery_pending
                            && !res.packets.is_empty()
                            && !is_video_padding(&pkt)
                        {
                            res.lost = true;
                            st.h265_recovery_pending = false;
                        }
                        drop(st);
                        if res.lost && !res.keyframe {
                            emit_router.request_keyframe_with_reason(
                                &emit_client,
                                &emit_slot,
                                &emit_rid,
                                KeyframeRequestReason::H265Assembly,
                                true,
                            );
                        }
                        for (i, p) in res.packets.iter().enumerate() {
                            if !emit_live.load(Ordering::Acquire) {
                                return;
                            }
                            emit_router.forward_video_internal(
                                &emit_client,
                                &emit_slot,
                                &emit_rid,
                                p,
                                enqueued_at,
                                cur_policy,
                                true,
                                mime,
                                res.keyframe && i == 0,
                                Some(&emit_source),
                                Some(&res.packets),
                            );
                        }
                        if let Some(ref c) = emit_gop {
                            c.observe(mime, res.packets, res.keyframe, res.lost, enqueued_at);
                        }
                        return;
                    }

                    st.h265_frame = H265ForwardFrame::new();
                    st.h265_recovery_pending = false;
                    if mime.eq_ignore_ascii_case(MIME_TYPE_H264) {
                        let mut res = st.h264_frame.push(&pkt, enqueued_at);
                        if encrypted && !res.packets.is_empty() && !is_video_padding(&pkt) {
                            let mut admitted = false;
                            for p in &res.packets {
                                match st.encrypted_dimensions.push(Some(p), enqueued_at) {
                                    Ok(Some(_)) => admitted = true,
                                    Ok(None) => {}
                                    Err(_) => {
                                        admitted = false;
                                        break;
                                    }
                                }
                            }
                            if !admitted {
                                drop(st);
                                if let Some(ref c) = emit_gop {
                                    c.invalidate();
                                }
                                emit_router.request_keyframe_with_reason(
                                    &emit_client,
                                    &emit_slot,
                                    &emit_rid,
                                    KeyframeRequestReason::H264Assembly,
                                    true,
                                );
                                return;
                            }
                        }
                        if st.dispatch_recovery && !res.packets.is_empty() {
                            if !res.keyframe {
                                st.discard_recovery_count
                                    .fetch_add(res.packets.len() as u64, Ordering::Relaxed);
                                drop(st);
                                if let Some(ref c) = emit_gop {
                                    c.invalidate();
                                }
                                if !is_video_padding(&pkt) {
                                    emit_router.request_keyframe_with_reason(
                                        &emit_client,
                                        &emit_slot,
                                        &emit_rid,
                                        KeyframeRequestReason::H264Assembly,
                                        true,
                                    );
                                }
                                return;
                            }
                            st.dispatch_recovery = false;
                        }
                        if st.h264_recovery_pending
                            && !res.packets.is_empty()
                            && !is_video_padding(&pkt)
                        {
                            res.lost = true;
                            st.h264_recovery_pending = false;
                        }
                        drop(st);
                        if res.lost && !res.keyframe {
                            emit_router.request_keyframe_with_reason(
                                &emit_client,
                                &emit_slot,
                                &emit_rid,
                                KeyframeRequestReason::H264Assembly,
                                true,
                            );
                        }
                        for (i, p) in res.packets.iter().enumerate() {
                            if !emit_live.load(Ordering::Acquire) {
                                return;
                            }
                            emit_router.forward_video_internal(
                                &emit_client,
                                &emit_slot,
                                &emit_rid,
                                p,
                                enqueued_at,
                                cur_policy,
                                true,
                                mime,
                                res.keyframe && i == 0,
                                Some(&emit_source),
                                None,
                            );
                        }
                        if let Some(ref c) = emit_gop {
                            c.observe(mime, res.packets, res.keyframe, res.lost, enqueued_at);
                        }
                        return;
                    }

                    st.h264_frame.reset_keep_hook();
                    st.h264_recovery_pending = false;
                    if st.dispatch_recovery {
                        if !mime.eq_ignore_ascii_case(MIME_TYPE_VP8)
                            || is_video_padding(&pkt)
                            || !st.dispatch_vp8.accept(&pkt)
                        {
                            st.discard_recovery_count.fetch_add(1, Ordering::Relaxed);
                            drop(st);
                            if !is_video_padding(&pkt) {
                                emit_router.request_keyframe_with_reason(
                                    &emit_client,
                                    &emit_slot,
                                    &emit_rid,
                                    KeyframeRequestReason::Vp8Bounds,
                                    true,
                                );
                            }
                            return;
                        }
                        st.dispatch_recovery = false;
                    }
                    drop(st);
                    emit_router.forward_video_internal(
                        &emit_client,
                        &emit_slot,
                        &emit_rid,
                        &pkt,
                        enqueued_at,
                        cur_policy,
                        true,
                        mime,
                        false,
                        Some(&emit_source),
                        None,
                    );
                },
            ),
        ));
        if let Some(ref diag) = ingress {
            diag.set_dispatch(&dispatch);
        }

        let mut reads = ReadStageTracker::default();
        let repair_poll = Duration::from_nanos(VIDEO_REPAIR_POLL as u64);
        let mut rtt_handle: Option<(u64, VideoRepairRttHandle)> = None;
        loop {
            if !live.load(Ordering::Acquire) {
                break;
            }
            let discarded = discard_recovery_count.swap(0, Ordering::Relaxed);
            if discarded > 0 {
                dispatch.discard_recovery(discarded as usize);
            }
            let repairing = reorder.pending_count() > 0;
            let started = reads.begin(ingress.as_deref(), repairing);
            let read_res = if repairing {
                track.read_rtp_timeout_with_codec(repair_poll)
            } else {
                match track.read_rtp_with_codec() {
                    Some(item) => Ok(Some(item)),
                    None => Err(PeerError::Other("track closed".to_owned())),
                }
            };
            let now = now_time();
            if let Some(entered) = started {
                let result = match read_res {
                    Ok(Some(_)) => "packet",
                    Ok(None) => "timeout",
                    Err(_) => "error",
                };
                reads.end(repairing, entered, now, result);
            }
            match read_res {
                Ok(Some((pkt, codec_params))) => {
                    if !live.load(Ordering::Acquire) {
                        break;
                    }
                    if let Some(ref diag) = ingress {
                        diag.observe(&pkt, now);
                    }
                    reorder.push_formats(&pkt, codec_params.capability, now, |ordered, cap| {
                        dispatch.enqueue(&ordered, &cap);
                    });
                }
                Ok(None) => {}
                Err(_) => break,
            }
            if reorder.pending_count() > 0 {
                let ep = reorder.epoch();
                if let Some((h_ep, ref handle)) = rtt_handle {
                    if h_ep != ep {
                        rtt_handle = None;
                    } else if let Some(m) = handle.try_get() {
                        if m.rtt_ns > 0 && !m.measured_at.is_zero() {
                            let wait = adaptive_video_repair_wait(m.rtt_ns);
                            reorder.apply_repair_wait(ep, wait, m.measured_at, now);
                        }
                        rtt_handle = None;
                    }
                }
                if rtt_handle.is_none()
                    && let Some(ref peer) = repair_peer
                    && let Some(handle) = peer.request_video_repair_rtt()
                {
                    rtt_handle = Some((ep, handle));
                }
                reorder.flush_formats(now, false, |ordered, cap| {
                    dispatch.enqueue(&ordered, &cap);
                });
            } else {
                rtt_handle = None;
            }
        }
        let end_now = now_time();
        let reason = if live.load(Ordering::Acquire) {
            "track_ended"
        } else {
            "source_replaced"
        };
        reads.finish(reason, end_now);
        reorder.flush_formats(end_now, true, |ordered, cap| {
            dispatch.enqueue(&ordered, &cap);
        });
        let discarded = discard_recovery_count.swap(0, Ordering::Relaxed);
        if discarded > 0 {
            dispatch.discard_recovery(discarded as usize);
        }
        dispatch.finish(live.load(Ordering::Acquire));

        // Cleanup source & diagnostics registrations if we still own the slot.
        {
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let still_owner = st
                .slot_claims
                .get(client_id)
                .and_then(|m| m.get(&claim_key))
                .is_some_and(|c| c.token == token);
            if still_owner {
                if let Some(ref diag) = ingress
                    && st
                        .video_ingress
                        .get(&ingress_key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, diag))
                {
                    st.video_ingress.remove(&ingress_key);
                }
                if let Some(ref cache) = gop
                    && st
                        .gop_caches
                        .get(&ingress_key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, cache))
                {
                    st.gop_caches.remove(&ingress_key);
                }
                let mut remove_seen_rid = false;
                let mut remove_seen_slot = false;
                if let Some(by_slot) = st.video_sources.get_mut(client_id) {
                    if let Some(src) = by_slot.get_mut(slot)
                        && src.get(&rid).copied() == Some(ssrc)
                    {
                        src.remove(&rid);
                        remove_seen_rid = true;
                        if src.is_empty() {
                            by_slot.remove(slot);
                            remove_seen_slot = true;
                        }
                    }
                    if by_slot.is_empty() {
                        st.video_sources.remove(client_id);
                    }
                }
                if remove_seen_slot {
                    st.video_seen.remove(&VideoSourceRef {
                        publisher: client_id.to_owned(),
                        slot: slot.to_owned(),
                    });
                } else if remove_seen_rid
                    && let Some(seen) = st.video_seen.get_mut(&VideoSourceRef {
                        publisher: client_id.to_owned(),
                        slot: slot.to_owned(),
                    })
                {
                    seen.remove(&rid);
                }
                self.forget_keyframe_source_locked(&st, ssrc);
            }
        }
        self.release_slot(client_id, &claim_key, token);
    }

    // -----------------------------------------------------------------------
    // Track Loops for Live Peers (`router_slots.go`)
    // -----------------------------------------------------------------------

    fn browser_track_loop(
        self: &Arc<Self>,
        client_id: &str,
        pc: &Arc<PeerConnectionWrapper>,
        remote: Arc<RemoteTrack>,
    ) {
        let mut first = true;
        loop {
            let (wake, slot_opt) = {
                let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
                let still_current = st
                    .pub_peers
                    .get(client_id)
                    .is_some_and(|cur| Arc::ptr_eq(cur, pc));
                if !still_current {
                    wake_track_readers_locked(&mut st, client_id);
                    return;
                }
                let wake = st
                    .track_wake
                    .entry(client_id.to_owned())
                    .or_insert_with(|| Arc::new((Mutex::new(0), Condvar::new())))
                    .clone();
                let declared = st
                    .track_slots
                    .get(client_id)
                    .and_then(|m| m.get(remote.id()))
                    .cloned();
                let resolved = match declared {
                    Some(s) if slot_is_video(&s) == Some(remote.is_video()) => Some(s),
                    _ if first => Some(default_slot(remote.is_video()).to_owned()),
                    _ => None,
                };
                (wake, resolved)
            };
            let seq_before = *wake.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = slot_opt {
                if remote.is_video() {
                    self.read_video_loop(client_id, &slot, remote.as_ref());
                } else {
                    self.read_loop(
                        client_id,
                        &slot,
                        remote.as_ref(),
                        remote.audio_level_ext_id(),
                    );
                }
            }
            if pc.is_closed() {
                return;
            }
            first = false;
            wait_wake(&wake, seq_before, pc);
            if pc.is_closed() {
                return;
            }
        }
    }

    fn native_track_loop(
        self: &Arc<Self>,
        publisher_id: &str,
        pc: &Arc<PeerConnectionWrapper>,
        remote: Arc<RemoteTrack>,
    ) {
        loop {
            let (wake, slot) = {
                let st = self.state.read().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = st.native_peers.get(publisher_id) else {
                    return;
                };
                if !Arc::ptr_eq(&entry.pc, pc) {
                    return;
                }
                let slot = st
                    .native_slots
                    .get(publisher_id)
                    .and_then(|m| m.get(remote.id()))
                    .cloned()
                    .unwrap_or_default();
                (Arc::clone(&entry.wake), slot)
            };
            let seq_before = *wake.0.lock().unwrap_or_else(|e| e.into_inner());
            if native_slot(&slot) && slot_is_video(&slot) == Some(remote.is_video()) {
                if remote.is_video() {
                    self.read_video_loop_internal(
                        publisher_id,
                        &slot,
                        remote.as_ref(),
                        Some(Arc::clone(pc)),
                    );
                } else {
                    self.read_loop_internal(
                        publisher_id,
                        &slot,
                        remote.as_ref(),
                        0,
                        Some(Arc::clone(pc)),
                    );
                }
            } else {
                warn!(
                    client_id = publisher_id,
                    track_id = remote.id(),
                    "router: native track not declared as screen or screenaudio"
                );
            }
            if pc.is_closed() {
                return;
            }
            wait_wake(&wake, seq_before, pc);
            if pc.is_closed() {
                return;
            }
        }
    }

    // -----------------------------------------------------------------------
    // Keyframe Routing (`router_keyframe.go`)
    // -----------------------------------------------------------------------

    /// Sends a rate-limited PLI keyframe request to `publisher_id`
    /// (`router_keyframe.go:RequestKeyframe`).
    pub fn request_keyframe(&self, publisher_id: &str, slot: &str, rid: &str) {
        self.request_keyframe_with_reason(
            publisher_id,
            slot,
            rid,
            KeyframeRequestReason::Explicit,
            false,
        );
    }

    /// Viewer-initiated signaling keyframe request (`router_keyframe.go:RequestViewerKeyframe`).
    pub fn request_viewer_keyframe(
        &self,
        subscriber_id: &str,
        publisher_id: &str,
        slot: &str,
    ) -> bool {
        if subscriber_id == publisher_id {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let ch = st.client_chan.get(publisher_id).copied().unwrap_or(0);
            let has_src = st
                .video_sources
                .get(publisher_id)
                .and_then(|m| m.get(slot))
                .is_some_and(|s| !s.is_empty());
            drop(st);
            let published = self
                .watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .video_publications(publisher_id)
                .iter()
                .any(|p| p.publisher_id == publisher_id && p.slot == slot);
            let valid = published && ch > 0 && has_src;
            if valid {
                self.request_keyframe_with_reason(
                    publisher_id,
                    slot,
                    "",
                    KeyframeRequestReason::Explicit,
                    true,
                );
            }
            return valid;
        }
        let sender_ssrc = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            st.pub_tracks
                .get(subscriber_id)
                .and_then(|m| m.get(publisher_id))
                .and_then(|t| t.video.get(slot))
                .map(|s| s.track.ssrc())
        };
        let Some(ssrc) = sender_ssrc else {
            return false;
        };
        self.relay_keyframe_by_ssrc(subscriber_id, ssrc);
        true
    }

    /// Requests a keyframe for the exact recording source SSRC
    /// (`voice.go:RequestSourceKeyframe`).
    pub fn request_source_keyframe(&self, publisher: &str, slot: &str, ssrc: u32) {
        let found_rid = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            st.video_sources
                .get(publisher)
                .and_then(|m| m.get(slot))
                .and_then(|layers| {
                    layers
                        .iter()
                        .find(|(_, s)| **s == ssrc)
                        .map(|(rid, _)| rid.clone())
                })
        };
        if let Some(rid) = found_rid {
            self.request_keyframe_with_reason(
                publisher,
                slot,
                &rid,
                KeyframeRequestReason::RecordingSource,
                false,
            );
        }
    }

    fn relay_keyframe_by_ssrc(&self, subscriber_id: &str, sender_ssrc: u32) {
        let resolved = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut found = None;
            if let Some(by_pub) = st.pub_tracks.get(subscriber_id) {
                'outer: for (pub_id, tracks) in by_pub {
                    for (slot, output) in &tracks.video {
                        if output.track.ssrc() == sender_ssrc {
                            let rid = self.preferred_rid_locked(&st, subscriber_id, pub_id, slot);
                            let current_ssrc = output.video_source.load(Ordering::Acquire);
                            let current_rid = st
                                .video_sources
                                .get(pub_id)
                                .and_then(|m| m.get(slot))
                                .and_then(|layers| {
                                    layers
                                        .iter()
                                        .find(|(_, s)| current_ssrc != 0 && **s == current_ssrc)
                                        .map(|(r, _)| r.clone())
                                });
                            found = Some((
                                pub_id.clone(),
                                slot.clone(),
                                rid,
                                current_rid,
                                Arc::clone(output),
                            ));
                            break 'outer;
                        }
                    }
                }
            }
            found
        };

        let Some((owner, source_slot, rid, current_rid, requester)) = resolved else {
            return;
        };
        if !self.active_watch_locked(subscriber_id, &owner, &source_slot) {
            return;
        }
        let now = now_time();
        let same_layer = current_rid.as_deref().is_none_or(|c| c == rid);
        if same_layer
            && self.gop_servable(&owner, &source_slot, &rid, now)
            && requester.gop_refill.request_refill(now)
        {
            return;
        }
        let backlog = requester.video_backlog_ns();
        let allowed = requester
            .video_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keyframe_gate
            .allow(now, backlog);
        if !allowed {
            self.record_deferred_keyframe(&owner, &source_slot, &rid);
            return;
        }
        if let Some(cur) = current_rid
            && cur != rid
        {
            self.request_keyframe_with_reason(
                &owner,
                &source_slot,
                &cur,
                KeyframeRequestReason::ViewerFeedback,
                false,
            );
        }
        self.request_keyframe_with_reason(
            &owner,
            &source_slot,
            &rid,
            KeyframeRequestReason::ViewerFeedback,
            false,
        );
    }

    fn gop_servable(&self, publisher: &str, slot: &str, rid: &str, now: Time) -> bool {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        let Some(cache) = st.gop_caches.get(&VideoIngressKey {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
            rid: rid.to_owned(),
        }) else {
            return false;
        };
        cache.servable(now, MIME_TYPE_H264)
            || cache.servable(now, MIME_TYPE_H265)
            || cache.servable(now, MIME_TYPE_VP8)
    }

    fn record_deferred_keyframe(&self, publisher_id: &str, slot: &str, rid: &str) {
        let ingress = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            st.video_ingress
                .get(&VideoIngressKey {
                    publisher: publisher_id.to_owned(),
                    slot: slot.to_owned(),
                    rid: rid.to_owned(),
                })
                .cloned()
        };
        if let Some(diag) = ingress {
            diag.record_keyframe_request(
                KeyframeRequestReason::ViewerFeedback,
                KeyframeRequestOutcome::Requested,
                None,
            );
            diag.record_keyframe_request(
                KeyframeRequestReason::ViewerFeedback,
                KeyframeRequestOutcome::Deferred,
                None,
            );
        }
    }

    fn request_keyframe_with_reason(
        &self,
        publisher_id: &str,
        slot: &str,
        rid: &str,
        reason: KeyframeRequestReason,
        async_write: bool,
    ) {
        let (writer, ssrc, ingress) = {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let mut chosen_rid = rid.to_owned();
            let mut ssrc = 0u32;
            if let Some(layers) = st.video_sources.get(publisher_id).and_then(|m| m.get(slot)) {
                if let Some(&s) = layers.get(rid) {
                    ssrc = s;
                } else if let Some((r, &s)) = layers.iter().next() {
                    chosen_rid = r.clone();
                    ssrc = s;
                }
            }
            let writer = rtcp_writer_locked(&st, publisher_id, slot, &chosen_rid);
            let ingress = st
                .video_ingress
                .get(&VideoIngressKey {
                    publisher: publisher_id.to_owned(),
                    slot: slot.to_owned(),
                    rid: chosen_rid,
                })
                .cloned();
            (writer, ssrc, ingress)
        };
        let Some(writer) = writer else {
            return;
        };
        if ssrc == 0 {
            return;
        }
        if let Some(ref diag) = ingress {
            diag.record_keyframe_request(reason, KeyframeRequestOutcome::Requested, None);
        }
        if !self.claim_keyframe_request(ssrc, now_time()) {
            if let Some(ref diag) = ingress {
                diag.record_keyframe_request(reason, KeyframeRequestOutcome::Coalesced, None);
            }
            return;
        }
        if !async_write {
            Self::write_keyframe_request(&writer, publisher_id, ssrc, ingress.as_ref(), reason);
            return;
        }
        {
            let mut inflight = self
                .keyframe_write_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !inflight.insert(ssrc) {
                if let Some(ref diag) = ingress {
                    diag.record_keyframe_request(reason, KeyframeRequestOutcome::Coalesced, None);
                }
                return;
            }
        }
        struct InflightKeyframeGuard {
            mu: Arc<Mutex<HashSet<u32>>>,
            ssrc: u32,
        }
        impl Drop for InflightKeyframeGuard {
            fn drop(&mut self) {
                self.mu
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&self.ssrc);
            }
        }
        let mu = Arc::clone(&self.keyframe_write_mu);
        let pub_id = publisher_id.to_owned();
        thread::spawn(move || {
            let _guard = InflightKeyframeGuard { mu, ssrc };
            Self::write_keyframe_request(&writer, &pub_id, ssrc, ingress.as_ref(), reason);
        });
    }

    fn write_keyframe_request(
        writer: &Arc<dyn RtcpWriter>,
        publisher_id: &str,
        ssrc: u32,
        ingress: Option<&Arc<VideoIngressDiagnostic>>,
        reason: KeyframeRequestReason,
    ) {
        match writer.write_pli(ssrc) {
            Ok(()) => {
                if let Some(diag) = ingress {
                    diag.record_keyframe_request(
                        reason,
                        KeyframeRequestOutcome::WriteSucceeded,
                        None,
                    );
                }
            }
            Err(e) => {
                if let Some(diag) = ingress {
                    diag.record_keyframe_request(reason, KeyframeRequestOutcome::WriteFailed, None);
                }
                debug!(publisher_id, error = %e, "router: PLI write failed");
            }
        }
    }

    fn claim_keyframe_request(&self, ssrc: u32, now: Time) -> bool {
        let mut last_map = self.keyframe_mu.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&last) = last_map.get(&ssrc)
            && !last.is_zero()
            && now >= last
            && now.sub(last) < KEYFRAME_REQUEST_WINDOW
        {
            return false;
        }
        if last_map.len() >= KEYFRAME_SWEEP_THRESHOLD {
            last_map.retain(|_, &mut last| now >= last && now.sub(last) < KEYFRAME_REQUEST_WINDOW);
        }
        last_map.insert(ssrc, now);
        true
    }

    fn forget_keyframe_source_locked(&self, st: &RouterState, ssrc: u32) {
        for slots in st.video_sources.values() {
            for layers in slots.values() {
                if layers.values().any(|&s| s == ssrc) {
                    return;
                }
            }
        }
        self.keyframe_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ssrc);
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// Starts the one-shot bandwidth probe of a viewer that has not received
    /// video yet, at the measured rate of what it watches
    /// (`video_startup.go:startVideoProbe`).
    fn start_video_probe(
        &self,
        slot: &PubSlot,
        packet: &RtpPacket,
        delivery: &MediaDelivery,
        now: Time,
    ) {
        if packet.payload.is_empty() || is_video_padding(packet) {
            return;
        }
        let (Some(pacer), Some(egress)) = (&slot.pacer, &slot.egress) else {
            return;
        };
        let ssrc = slot.track.ssrc();
        if !egress.active() || !pacer.video_probe_pending(ssrc) {
            return;
        }
        if let Some(demand) = self.video_startup_demand(delivery, now) {
            pacer.start_video(ssrc, demand);
        }
    }

    /// Measured incoming rate of everything the recipient watches, or `None`
    /// while its transport cannot carry the probe or it may not receive this
    /// stream (`video_startup.go:videoStartupDemand`).
    fn video_startup_demand(&self, delivery: &MediaDelivery, now: Time) -> Option<i64> {
        let recipient = delivery.recipient_id.as_str();
        let channel_of = |st: &RouterState, client: &str| {
            st.client_chan.get(client).copied().unwrap_or_default()
        };
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if delivery.tap
            || st.pub_peers.get(recipient)?.connection_state() != ConnectionState::Connected
            || channel_of(&st, recipient) != delivery.recipient_channel_id
            || channel_of(&st, &delivery.sender_id) != delivery.channel_id
            || !self.publisher_allowed_locked(&st, recipient, &delivery.sender_id)
        {
            return None;
        }
        let watched = {
            let watches = self.watch_mgr.read().unwrap_or_else(|e| e.into_inner());
            if !watches.watch_allowed(delivery) {
                return None;
            }
            watches.watched_streams(recipient)
        };
        let rates = watched.into_iter().filter_map(|(publisher, slot, pref)| {
            if channel_of(&st, &publisher) != delivery.recipient_channel_id
                || !self.publisher_allowed_locked(&st, recipient, &publisher)
            {
                return None;
            }
            let sources = st.video_sources.get(&publisher)?.get(&slot)?;
            let layers: &[&str] = if sources.contains_key("") {
                &[""]
            } else {
                layer_fallback(&pref)
            };
            layers.iter().find_map(|&rid| {
                let ingress = st.video_ingress.get(&VideoIngressKey {
                    publisher: publisher.clone(),
                    slot: slot.clone(),
                    rid: rid.to_owned(),
                })?;
                if sources.get(rid) != Some(&ingress.ssrc()) {
                    return None;
                }
                let sample = ingress.stage_snapshot(now);
                sample.bitrate_bps.filter(|_| !sample.stale)
            })
        });
        Some(clamp_startup_demand(rates))
    }

    /// Replaces one outgoing video track whose decoder stalled at the viewer.
    /// Audio and the transport stay as they are
    /// (`video_receiver_recovery.go:ResetStreamReceiver`).
    pub fn reset_stream_receiver(
        &self,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        revision: u64,
    ) -> Result<(), ReceiverRecoveryError> {
        if (slot != SLOT_CAM && slot != SLOT_SCREEN)
            || generation == 0
            || session == 0
            || revision == 0
        {
            return Err(ReceiverRecoveryError::WatchUnavailable);
        }
        let peer = self
            .state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pub_peers
            .get(subscriber)
            .cloned()
            .ok_or(ReceiverRecoveryError::WatchUnavailable)?;
        let (result, hook) = {
            // Signaling first, then the router, as everywhere else: an offer or
            // answer must not be built from a half-replaced sender.
            let _signaling = peer.lock_signaling();
            let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
            let before = self.receiver_reset_allowed_locked(
                &st, &peer, subscriber, publisher, slot, generation, session, revision,
            )?;
            // Remove before add, and at once: only then is the transceiver reused.
            let deferred = std::mem::replace(&mut st.defer_track_removals, false);
            self.remove_slot_locked(&mut st, subscriber, publisher, slot);
            let added = self.add_slot_locked(&mut st, subscriber, publisher, slot);
            st.defer_track_removals = deferred;
            peer.video_recovery()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .record_transceiver_growth(before, peer.transceiver_count());
            // The old sender is gone either way, so negotiate even on failure.
            let result = added
                .then_some(())
                .ok_or(ReceiverRecoveryError::CouldNotCreateOutput);
            (result, st.on_renegotiate.clone())
        };
        if let Some(hook) = hook {
            hook(subscriber);
        }
        result
    }

    /// Checks everything a receiver reset needs, spends one attempt and returns
    /// the transceiver count before the replacement.
    #[allow(clippy::too_many_arguments)]
    fn receiver_reset_allowed_locked(
        &self,
        st: &RouterState,
        peer: &Arc<PeerConnectionWrapper>,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        generation: u64,
        session: u64,
        revision: u64,
    ) -> Result<usize, ReceiverRecoveryError> {
        let channel = st.client_chan.get(subscriber).copied().unwrap_or_default();
        let current = st
            .pub_peers
            .get(subscriber)
            .is_some_and(|p| Arc::ptr_eq(p, peer))
            && channel > 0
            && st.client_chan.get(publisher) == Some(&channel)
            && self.publisher_allowed_locked(st, subscriber, publisher)
            && self
                .watch_mgr
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .watch_current(subscriber, publisher, slot, generation, session, revision);
        let output = st
            .pub_tracks
            .get(subscriber)
            .and_then(|publishers| publishers.get(publisher))
            .and_then(|tracks| tracks.video.get(slot));
        let (true, Some(output), SignalingState::Stable) =
            (current, output, peer.signaling_state())
        else {
            return Err(ReceiverRecoveryError::WatchUnavailable);
        };
        if !peer.sender_negotiated(output.sender_id) {
            return Err(ReceiverRecoveryError::NoActiveNegotiatedOutput);
        }
        peer.video_recovery()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .try_begin(now_time())?;
        Ok(peer.transceiver_count())
    }

    fn active_watch_locked(&self, subscriber: &str, publisher: &str, slot: &str) -> bool {
        let ws = watch_slot(slot);
        if ws.is_empty() {
            return true;
        }
        let mut d = MediaDelivery {
            sender_id: publisher.to_owned(),
            recipient_id: subscriber.to_owned(),
            slot: ws.to_owned(),
            ..MediaDelivery::default()
        };
        let wm = self.watch_mgr.read().unwrap_or_else(|e| e.into_inner());
        wm.capture_watch(&mut d);
        wm.watch_allowed(&d)
    }

    fn claim_slot_from(
        &self,
        client_id: &str,
        key: &str,
        track_id: &str,
        native: Option<Arc<PeerConnectionWrapper>>,
    ) -> Option<(u64, Arc<AtomicBool>)> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(previous) = st.slot_claims.get(client_id).and_then(|m| m.get(key)) {
            let slot = key.split(SLOT_SEP).next().unwrap_or(key);
            let declared = if native.is_some() {
                st.native_slots.get(client_id)
            } else {
                st.track_slots.get(client_id)
            };
            let prev_declared = if previous.native.is_some() {
                st.native_slots.get(client_id)
            } else {
                st.track_slots.get(client_id)
            };
            let prev_still_declared = prev_declared
                .and_then(|m| m.get(&previous.track_id))
                .is_some_and(|s| !s.is_empty());
            let new_declared_slot = declared
                .and_then(|m| m.get(track_id))
                .map(String::as_str)
                .unwrap_or("");
            if previous.track_id.is_empty()
                || track_id.is_empty()
                || prev_still_declared
                || new_declared_slot != slot
            {
                return None;
            }
            previous.live.store(false, Ordering::Release);
        }
        st.slot_epoch += 1;
        let token = st.slot_epoch;
        let live = Arc::new(AtomicBool::new(true));
        let is_native = native.is_some();
        st.slot_claims
            .entry(client_id.to_owned())
            .or_default()
            .insert(
                key.to_owned(),
                SlotClaim {
                    live: Arc::clone(&live),
                    token,
                    track_id: track_id.to_owned(),
                    gop: None,
                    native,
                },
            );
        self.retire_other_peer_slot_locked(&mut st, client_id, key, is_native);
        drop(st);
        self.invalidate_voice_fanouts();
        Some((token, live))
    }

    fn retire_other_peer_slot_locked(
        &self,
        st: &mut RouterState,
        publisher_id: &str,
        keep: &str,
        keep_is_native: bool,
    ) {
        let slot = keep.split(SLOT_SEP).next().unwrap_or(keep);
        let to_retire: Vec<(String, String, bool)> = st
            .slot_claims
            .get(publisher_id)
            .map(|claims| {
                claims
                    .iter()
                    .filter_map(|(key, claim)| {
                        if key == keep || claim.native.is_some() == keep_is_native {
                            return None;
                        }
                        let (claim_slot, rid, is_video) = match key.split_once(SLOT_SEP) {
                            Some((s, r)) => (s, r, true),
                            None => (key.as_str(), "", false),
                        };
                        if claim_slot != slot {
                            return None;
                        }
                        let declared = if claim.native.is_some() {
                            st.native_slots.get(publisher_id)
                        } else {
                            st.track_slots.get(publisher_id)
                        };
                        if declared
                            .and_then(|m| m.get(&claim.track_id))
                            .is_some_and(|s| !s.is_empty())
                        {
                            return None;
                        }
                        Some((key.clone(), rid.to_owned(), is_video))
                    })
                    .collect()
            })
            .unwrap_or_default();

        for (key, rid, is_video) in to_retire {
            if let Some(claims) = st.slot_claims.get_mut(publisher_id)
                && let Some(claim) = claims.remove(&key)
            {
                claim.live.store(false, Ordering::Release);
            }
            if !is_video {
                continue;
            }
            let mut removed_ssrc = 0u32;
            if let Some(by_slot) = st.video_sources.get_mut(publisher_id) {
                if let Some(sources) = by_slot.get_mut(slot) {
                    if let Some(s) = sources.remove(&rid) {
                        removed_ssrc = s;
                    }
                    if sources.is_empty() {
                        by_slot.remove(slot);
                    }
                }
                if by_slot.is_empty() {
                    st.video_sources.remove(publisher_id);
                }
            }
            if removed_ssrc != 0 {
                self.forget_keyframe_source_locked(st, removed_ssrc);
            }
            if let Some(seen) = st.video_seen.get_mut(&VideoSourceRef {
                publisher: publisher_id.to_owned(),
                slot: slot.to_owned(),
            }) {
                seen.remove(&rid);
            }
            let ingress_key = VideoIngressKey {
                publisher: publisher_id.to_owned(),
                slot: slot.to_owned(),
                rid,
            };
            st.video_ingress.remove(&ingress_key);
            if let Some(cache) = st.gop_caches.remove(&ingress_key) {
                cache.invalidate();
            }
        }
    }

    fn release_slot(&self, client_id: &str, key: &str, token: u64) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let Some(claims) = st.slot_claims.get_mut(client_id) else {
            return;
        };
        if claims.get(key).is_none_or(|c| c.token != token) {
            return;
        }
        if let Some(c) = claims.remove(key) {
            c.live.store(false, Ordering::Release);
        }
        if claims.is_empty() {
            st.slot_claims.remove(client_id);
        }
    }

    fn target_subscribers_locked(
        &self,
        st: &RouterState,
        sender_id: &str,
        slot: &str,
    ) -> Vec<String> {
        let echo = self.echo_scope.read().unwrap_or_else(|e| e.into_inner());
        if echo.in_echo(sender_id, &st.client_chan) {
            return vec![sender_id.to_owned()];
        }
        drop(echo);

        if slot == SLOT_MIC
            && let Some(cfg) = st.whispers.get(sender_id)
            && cfg.active
        {
            return self
                .whisper_targets_locked(st, sender_id, cfg)
                .into_iter()
                .collect();
        }
        let Some(&ch) = st.client_chan.get(sender_id) else {
            return Vec::new();
        };
        st.members
            .get(&ch)
            .map(|set| {
                set.iter()
                    .filter(|c| c.as_str() != sender_id)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn media_output_locked(
        &self,
        st: &RouterState,
        sender_id: &str,
        recipient_id: &str,
        slot: &str,
        tap: bool,
        target: OutputTarget,
    ) -> MediaOutput {
        let echo = self.echo_scope.read().unwrap_or_else(|e| e.into_inner());
        let ws = self.whisper_scope.read().unwrap_or_else(|e| e.into_inner());
        let sender_ch = st.client_chan.get(sender_id).copied().unwrap_or(0);
        let recip_ch = st.client_chan.get(recipient_id).copied().unwrap_or(0);
        let cfg_active = st.whispers.get(sender_id).is_some_and(|c| c.active);
        let is_whisper =
            slot == SLOT_MIC && echo.whisper_active(sender_id, cfg_active, &st.client_chan);
        let source_epoch = st
            .slot_claims
            .get(sender_id)
            .and_then(|m| m.get(slot))
            .map_or(0, |c| c.token);
        let whisper_revision = if slot == SLOT_MIC && st.whispers.contains_key(sender_id) {
            ws.scope_of(sender_id).map_or_else(
                || st.whispers.get(sender_id).map_or(0, |c| c.revision),
                |s| s.revision,
            )
        } else {
            0
        };
        let mut delivery = MediaDelivery {
            source_live: None,
            sender_id: sender_id.to_owned(),
            recipient_id: recipient_id.to_owned(),
            channel_id: sender_ch,
            recipient_channel_id: recip_ch,
            slot: slot.to_owned(),
            whisper: is_whisper,
            tap,
            source_epoch,
            whisper_revision,
            echo_epoch: echo.member_epoch(sender_id),
            codec: if slot_is_video(slot) == Some(false) {
                MIME_TYPE_OPUS.to_owned()
            } else {
                String::new()
            },
            publication: 0,
            watch_epoch: 0,
        };
        drop(ws);
        drop(echo);
        self.watch_mgr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .capture_watch(&mut delivery);
        MediaOutput { delivery, target }
    }

    fn media_commit(
        &self,
        delivery: &MediaDelivery,
        guard: Option<MediaGuard>,
        policy_revision: u64,
    ) -> MediaCommit {
        self.media_commit_with_mode(delivery, guard, policy_revision, MediaScopeMode::Try)
    }

    fn media_admit(
        &self,
        delivery: &MediaDelivery,
        guard: Option<MediaGuard>,
        policy_revision: u64,
    ) -> MediaCommit {
        self.media_commit_with_mode(delivery, guard, policy_revision, MediaScopeMode::Wait)
    }

    fn media_commit_with_mode(
        &self,
        delivery: &MediaDelivery,
        guard: Option<MediaGuard>,
        policy_revision: u64,
        mode: MediaScopeMode,
    ) -> MediaCommit {
        let echo_scope = Arc::clone(&self.echo_scope);
        let whisper_scope = Arc::clone(&self.whisper_scope);
        let watch_mgr = Arc::clone(&self.watch_mgr);
        let video_limits = Arc::clone(&self.video_limits);

        build_media_commit(delivery.clone(), guard, move |del, write| {
            let is_video = del.slot == SLOT_CAM || del.slot == SLOT_SCREEN;
            if is_video {
                let mut res = Ok(());
                let _ = video_limits.try_with_policy_revision(policy_revision, || {
                    let (_, r) = run_media_scope_gate(
                        &echo_scope,
                        &whisper_scope,
                        &watch_mgr,
                        del,
                        mode,
                        &mut *write,
                    );
                    res = r;
                });
                res
            } else {
                let (_, r) = run_media_scope_gate(
                    &echo_scope,
                    &whisper_scope,
                    &watch_mgr,
                    del,
                    mode,
                    &mut *write,
                );
                r
            }
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn build_media_ticket(
        &self,
        delivery: &MediaDelivery,
        guard: Option<MediaGuard>,
        policy_revision: u64,
        video_source: u32,
        video_rid: &str,
        timing_ssrc: u32,
        timing_timestamp: u32,
    ) -> MediaTicket {
        let echo_scope = Arc::clone(&self.echo_scope);
        let whisper_scope = Arc::clone(&self.whisper_scope);
        let watch_mgr = Arc::clone(&self.watch_mgr);
        let scope_check: ScopeCheckFn = Arc::new(move |del, mode, commit| {
            let sc_mode = match mode {
                EgressScopeMode::Try => MediaScopeMode::Try,
                EgressScopeMode::Wait => MediaScopeMode::Wait,
            };
            let (busy, _) = run_media_scope_gate(
                &echo_scope,
                &whisper_scope,
                &watch_mgr,
                del,
                sc_mode,
                || {
                    commit();
                    Ok(())
                },
            );
            busy
        });
        let video_limits = Arc::clone(&self.video_limits);
        let policy_check: PolicyCheckFn =
            Arc::new(
                move |rev, commit| match video_limits.try_with_policy_revision(rev, commit) {
                    Some(true) => PolicyCheckOutcome::Allowed,
                    Some(false) => PolicyCheckOutcome::RevisionMismatch,
                    None => PolicyCheckOutcome::Busy,
                },
            );
        let guard_fn: Option<MediaGuardFn> = guard.map(|g| {
            Arc::new(move |del: &MediaDelivery, commit: &mut dyn FnMut()| {
                let _ = g(del, &mut || {
                    commit();
                    Ok(())
                });
            }) as MediaGuardFn
        });
        MediaTicket {
            id: 0,
            expires: Time::default(),
            delivery: delivery.clone(),
            guard: guard_fn,
            scope_check: Some(scope_check),
            policy_check: Some(policy_check),
            source_timing: Some(Arc::clone(&self.source_timing)),
            video_revision: policy_revision,
            csrc: Vec::new(),
            video_source,
            video_rid: video_rid.to_owned(),
            video_media: false,
            timing_ssrc,
            timing_timestamp,
        }
    }

    fn mark_video_seen(&self, sender_id: &str, slot: &str, rid: &str, pkt: &RtpPacket, now: Time) {
        if is_video_padding(pkt) {
            return;
        }
        let sref = VideoSourceRef {
            publisher: sender_id.to_owned(),
            slot: slot.to_owned(),
        };
        {
            let st = self.state.read().unwrap_or_else(|e| e.into_inner());
            let matches = st
                .video_sources
                .get(sender_id)
                .and_then(|m| m.get(slot))
                .and_then(|l| l.get(rid))
                .copied()
                == Some(pkt.header.ssrc);
            if !matches {
                return;
            }
            if let Some(last) = st.video_seen.get(&sref).and_then(|m| m.get(rid)).copied()
                && now >= last
                && now.sub(last) < VIDEO_SEEN_REFRESH
            {
                return;
            }
        }
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let matches = st
            .video_sources
            .get(sender_id)
            .and_then(|m| m.get(slot))
            .and_then(|l| l.get(rid))
            .copied()
            == Some(pkt.header.ssrc);
        if matches {
            st.video_seen
                .entry(sref)
                .or_default()
                .insert(rid.to_owned(), now);
        }
    }

    fn accept_layer_locked(
        &self,
        st: &RouterState,
        subscriber: &str,
        publisher: &str,
        slot: &str,
        rid: &str,
    ) -> bool {
        let Some(src) = st.video_sources.get(publisher).and_then(|m| m.get(slot)) else {
            return true;
        };
        if src.is_empty() || src.contains_key("") {
            return true;
        }
        let selected = self.preferred_rid_locked(st, subscriber, publisher, slot);
        if selected.is_empty() || rid == selected {
            return true;
        }
        if let Some(output) = st
            .pub_tracks
            .get(subscriber)
            .and_then(|m| m.get(publisher))
            .and_then(|t| t.video.get(slot))
            && let Some(&layer_ssrc) = src.get(rid)
            && layer_ssrc != 0
        {
            return output.video_source.load(Ordering::Acquire) == layer_ssrc;
        }
        false
    }

    fn preferred_rid_locked(
        &self,
        st: &RouterState,
        subscriber: &str,
        publisher: &str,
        slot: &str,
    ) -> String {
        let Some(src) = st.video_sources.get(publisher).and_then(|m| m.get(slot)) else {
            return String::new();
        };
        let seen = st.video_seen.get(&VideoSourceRef {
            publisher: publisher.to_owned(),
            slot: slot.to_owned(),
        });
        let stream_pref = self
            .watch_mgr
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .stream_layer_pref(subscriber, publisher, slot);
        let pref = if !stream_pref.is_empty() {
            stream_pref.as_str()
        } else {
            st.layer_prefs
                .get(subscriber)
                .map(String::as_str)
                .unwrap_or("h")
        };
        let now = now_time();
        for &candidate in layer_fallback(pref) {
            if !src.contains_key(candidate) {
                continue;
            }
            let fresh = seen
                .and_then(|m| m.get(candidate))
                .is_none_or(|&last| last.is_zero() || now.sub(last) < SECOND);
            if fresh {
                return candidate.to_owned();
            }
        }
        String::new()
    }

    /// Reports whether a recorder tap is currently consuming `publisher`'s `slot`
    /// (`video_audience.go:videoRecordingConsumer`).
    fn video_recording_consumer_locked(
        &self,
        st: &RouterState,
        publisher: &str,
        slot: &str,
    ) -> bool {
        let tap_id = sender_video_tap_id_locked(st, publisher);
        let echo = self.echo_scope.read().unwrap_or_else(|e| e.into_inner());
        let echo_allowed = !echo.in_echo(publisher, &st.client_chan);
        let has_video_output = st.video_outputs.contains_key(&tap_id);
        let scoped = st.scoped_video_outputs.contains_key(&tap_id);
        let rec_slot = recording_video_slot_locked(st, publisher);
        video_recording_consumer(
            &tap_id,
            slot,
            echo_allowed,
            has_video_output,
            scoped,
            rec_slot,
        )
    }
}

pub(crate) fn send_error_kind(kind: std::io::ErrorKind, os_error: Option<i32>) -> WriteErrorKind {
    use std::io::ErrorKind;
    match (kind, os_error) {
        (ErrorKind::TimedOut, _) => WriteErrorKind::Timeout,
        // ENOBUFS on Linux; WSAENOBUFS and WSAEWOULDBLOCK on Windows.
        (ErrorKind::WouldBlock, _) | (_, Some(105 | 10_055 | 10_035)) => {
            WriteErrorKind::TransientBuffer
        }
        _ => WriteErrorKind::Other,
    }
}

fn run_media_scope_gate<F>(
    echo_scope: &RwLock<EchoScope>,
    whisper_scope: &RwLock<WhisperScopeTable>,
    watch_mgr: &RwLock<VideoWatchManager>,
    delivery: &MediaDelivery,
    mode: MediaScopeMode,
    write: F,
) -> (bool, Result<(), MediaWriteError>)
where
    F: FnOnce() -> Result<(), MediaWriteError>,
{
    let echo_guard = match mode {
        MediaScopeMode::Wait => echo_scope.read().unwrap_or_else(|e| e.into_inner()),
        MediaScopeMode::Try => match echo_scope.try_read() {
            Ok(g) => g,
            Err(_) => return (true, Ok(())),
        },
    };
    let whisper_guard = match mode {
        MediaScopeMode::Wait => whisper_scope.read().unwrap_or_else(|e| e.into_inner()),
        MediaScopeMode::Try => match whisper_scope.try_read() {
            Ok(g) => g,
            Err(_) => return (true, Ok(())),
        },
    };
    let echo_self = delivery.sender_id == delivery.recipient_id && delivery.echo_epoch != 0;
    let watch_gate = |del: &MediaDelivery,
                      m: MediaScopeMode,
                      run: &mut dyn FnMut() -> Result<(), MediaWriteError>|
     -> (bool, Result<(), MediaWriteError>) {
        if echo_self {
            return (false, run());
        }
        let wm = match m {
            MediaScopeMode::Wait => watch_mgr.read().unwrap_or_else(|e| e.into_inner()),
            MediaScopeMode::Try => match watch_mgr.try_read() {
                Ok(g) => g,
                Err(_) => return (true, Ok(())),
            },
        };
        if !wm.watch_allowed(del) {
            return (false, Ok(()));
        }
        (false, run())
    };
    gated_media_scope(
        &echo_guard,
        &whisper_guard,
        watch_gate,
        delivery,
        mode,
        write,
    )
}

fn publisher_slots_locked(st: &RouterState, publisher_id: &str) -> Vec<String> {
    let mut extra: BTreeSet<String> = BTreeSet::new();
    for map in [
        st.track_slots.get(publisher_id),
        st.native_slots.get(publisher_id),
    ]
    .into_iter()
    .flatten()
    {
        for slot in map.values() {
            if slot_is_video(slot).is_some() && !is_default_slot(slot) {
                extra.insert(slot.clone());
            }
        }
    }
    let mut out = vec![SLOT_MIC.to_owned(), SLOT_CAM.to_owned()];
    out.extend(extra);
    out
}

fn sender_tap_id_locked(st: &RouterState, sender_id: &str) -> String {
    let Some(&ch) = st.client_chan.get(sender_id) else {
        return String::new();
    };
    let mut ids: Vec<&String> = st.outputs.keys().collect();
    ids.sort();
    for tap_id in ids {
        if st.client_chan.get(tap_id).copied() == Some(ch) {
            return tap_id.clone();
        }
    }
    String::new()
}

fn sender_video_tap_id_locked(st: &RouterState, sender_id: &str) -> String {
    let Some(&ch) = st.client_chan.get(sender_id) else {
        return String::new();
    };
    let mut ids: Vec<&String> = st.video_outputs.keys().collect();
    ids.sort();
    for tap_id in ids {
        if st.client_chan.get(tap_id).copied() == Some(ch) {
            return tap_id.clone();
        }
    }
    String::new()
}

fn recording_video_slot_locked(st: &RouterState, publisher_id: &str) -> &'static str {
    for map in [
        st.track_slots.get(publisher_id),
        st.native_slots.get(publisher_id),
    ]
    .into_iter()
    .flatten()
    {
        if map.values().any(|s| s == SLOT_SCREEN) {
            return SLOT_SCREEN;
        }
    }
    SLOT_CAM
}

fn rtcp_writer_locked(
    st: &RouterState,
    publisher_id: &str,
    slot: &str,
    rid: &str,
) -> Option<Arc<dyn RtcpWriter>> {
    let claim_key = format!("{slot}{SLOT_SEP}{rid}");
    if let Some(claim) = st
        .slot_claims
        .get(publisher_id)
        .and_then(|m| m.get(&claim_key))
        && let Some(ref native) = claim.native
    {
        return Some(Arc::clone(native) as Arc<dyn RtcpWriter>);
    }
    st.rtcp_writers.get(publisher_id).cloned()
}

fn wake_track_readers_locked(st: &mut RouterState, publisher_id: &str) {
    if let Some(wake) = st.track_wake.remove(publisher_id) {
        bump_wake(&wake);
    }
}

fn bump_wake(wake: &(Mutex<u64>, Condvar)) {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    *seq = seq.wrapping_add(1);
    wake.1.notify_all();
}

fn wait_wake(wake: &(Mutex<u64>, Condvar), seq_before: u64, pc: &PeerConnectionWrapper) {
    let mut seq = wake.0.lock().unwrap_or_else(|e| e.into_inner());
    while *seq == seq_before && !pc.is_closed() {
        let (next, _) = wake
            .1
            .wait_timeout(seq, Duration::from_millis(25))
            .unwrap_or_else(|e| e.into_inner());
        seq = next;
    }
}

fn flush_track_removals(removals: Vec<PendingTrackRemoval>) {
    for r in removals {
        r.slot.stop_egress();
        if let Some(ref pc) = r.pc {
            pc.remove_sender(r.slot.sender_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;

    #[test]
    fn a_late_report_of_a_closed_share_changes_nothing() {
        let engine = Engine::new(&[], false).expect("engine");
        let peer = |id: &str| engine.new_peer_connection(id).expect("peer");
        let (owner, old, new) = (peer("owner"), peer("old"), peer("new"));
        let router = Router::new();
        let report = |ntp_time| SenderReport {
            ssrc: 7,
            ntp_time,
            ..SenderReport::default()
        };
        let keep = |pc: &PeerConnectionWrapper, ntp| {
            router.keep_source_report("alice", pc.inner.peer_instance_id, &report(ntp), 90_000);
        };
        let known = || {
            let mapping = router.source_timing.mapping("alice", 7, now_time());
            mapping.map(|m| m.ntp)
        };
        router.attach_native_peer("alice", Arc::clone(&old), Arc::clone(&owner));
        keep(&old, 1);
        assert_eq!(known(), Some(1));
        router.detach_native_peer("alice", &old);
        keep(&old, 2);
        assert_eq!(known(), None);
        // The next share may use the same SSRC.
        router.attach_native_peer("alice", Arc::clone(&new), owner);
        keep(&new, 3);
        keep(&old, 4);
        router.detach_native_peer("alice", &old);
        assert_eq!(known(), Some(3));
        engine.close();
    }
}
