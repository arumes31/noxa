//! Keyframe request diagnostics, video/voice ingress diagnostics, operator
//! video/route/timing diagnostics (`keyframe_diagnostics.go`,
//! `video_diagnostics.go`, `video_operator_diagnostics.go`,
//! `voice_diagnostics.go`, `stream_operator_route.go`,
//! `stream_operator_timing.go`).

use std::fmt;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use noxa_gocompat_time::Time;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::h264_forward::{H264DiscontinuityMask, H264RejectReason};
use crate::media_egress::{
    VideoH264RejectDiagnostics, VideoPacerDiagnostics, VideoRtxRepairDiagnostics,
    VideoStageCounter, VideoStageSnapshot,
};
use crate::rtp::{
    MILLISECOND, ReceptionReport, RtpPacket, SECOND, SLOT_CAM, SLOT_SCREEN, is_video_padding,
    unix_milli,
};
use crate::upstream_timing_diagnostic::{
    StreamRouteRequest, StreamTimingDiagnostics, StreamTimingRequest, UpstreamTimingSession,
};
use crate::video_ingress_dispatch::{VideoDispatchDiagnostics, VideoIngressDispatch};

/// Maximum publications included in [`VideoOperatorDiagnostics`].
pub const MAX_VIDEO_OPERATOR_PUBLICATIONS: usize = 32;
/// Maximum viewers included per publication in [`VideoOperatorDiagnostics`].
pub const MAX_VIDEO_OPERATOR_VIEWERS: usize = 32;
/// Maximum tracks included in voice diagnostics snapshots.
pub const MAX_VOICE_DIAGNOSTIC_TRACKS: usize = 64;

/// Cause of a keyframe request (`keyframe_diagnostics.go:keyframeRequestReason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum KeyframeRequestReason {
    Explicit = 0,
    ConsumerStart = 1,
    RecordingSource = 2,
    WatchStart = 3,
    QualityChange = 4,
    Vp8Bounds = 5,
    H264Assembly = 6,
    H265Assembly = 7,
    AwaitKeyframe = 8,
    ViewerFeedback = 9,
}

/// Outcome of a keyframe request (`keyframe_diagnostics.go:keyframeRequestOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum KeyframeRequestOutcome {
    Requested = 0,
    Coalesced = 1,
    WriteSucceeded = 2,
    WriteFailed = 3,
    Deferred = 4,
}

/// Per-reason keyframe request counters (`netproto.VideoKeyframeRequestCounters`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoKeyframeRequestCounters {
    pub requests: u64,
    pub coalesced: u64,
    pub write_succeeded: u64,
    pub write_failed: u64,
    #[serde(skip_serializing_if = "is_zero_u64", default)]
    pub deferred: u64,
}

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// Aggregated keyframe request diagnostics (`netproto.VideoKeyframeRequestDiagnostics`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoKeyframeRequestDiagnostics {
    pub consumer_start: VideoKeyframeRequestCounters,
    pub recording_source: VideoKeyframeRequestCounters,
    pub watch_start: VideoKeyframeRequestCounters,
    pub quality_change: VideoKeyframeRequestCounters,
    pub vp8_bounds: VideoKeyframeRequestCounters,
    pub h264_assembly: VideoKeyframeRequestCounters,
    pub h265_assembly: VideoKeyframeRequestCounters,
    pub await_keyframe: VideoKeyframeRequestCounters,
    pub viewer_feedback: VideoKeyframeRequestCounters,
    pub explicit: VideoKeyframeRequestCounters,
}

/// Reports whether `rid` is one of the diagnostic simulcast layers
/// (`video_diagnostics.go:diagnosticVideoRID`).
pub fn diagnostic_video_rid(rid: &str) -> bool {
    matches!(rid, "" | "q" | "h" | "f")
}

struct VideoIngressInner {
    ssrc: u32,
    started: Time,
    stage: VideoStageCounter,
    h264_rejects: Option<VideoH264RejectDiagnostics>,
    keyframe_requests: Option<VideoKeyframeRequestDiagnostics>,
}

/// Per-source video ingress diagnostic collector (`video_diagnostics.go`,
/// `keyframe_diagnostics.go`).
pub struct VideoIngressDiagnostic {
    inner: Mutex<VideoIngressInner>,
}

impl VideoIngressDiagnostic {
    pub fn new(ssrc: u32, started: Time) -> Self {
        Self {
            inner: Mutex::new(VideoIngressInner {
                ssrc,
                started,
                stage: VideoStageCounter::default(),
                h264_rejects: None,
                keyframe_requests: None,
            }),
        }
    }

    pub fn ssrc(&self) -> u32 {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).ssrc
    }

    pub fn started(&self) -> Time {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).started
    }

    pub fn observe(&self, packet: &RtpPacket, now: Time) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let media = !is_video_padding(packet) && !packet.payload.is_empty();
        inner
            .stage
            .observe(&packet.header, packet.marshal_size(), media, now);
    }

    pub fn reject_h264(&self, reason: H264RejectReason, mask: H264DiscontinuityMask) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let rejects = inner
            .h264_rejects
            .get_or_insert_with(VideoH264RejectDiagnostics::default);
        rejects.record(reason, mask);
    }

    /// Records a keyframe request event; if `epoch` is `Some(t)` and does not
    /// equal `self.started`, the update is ignored (`recordKeyframeRequest`).
    pub fn record_keyframe_request(
        &self,
        reason: KeyframeRequestReason,
        outcome: KeyframeRequestOutcome,
        epoch: Option<Time>,
    ) -> Time {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(expected) = epoch
            && inner.started != expected
        {
            return inner.started;
        }
        let diag = inner
            .keyframe_requests
            .get_or_insert_with(VideoKeyframeRequestDiagnostics::default);
        let counter = match reason {
            KeyframeRequestReason::ConsumerStart => &mut diag.consumer_start,
            KeyframeRequestReason::RecordingSource => &mut diag.recording_source,
            KeyframeRequestReason::WatchStart => &mut diag.watch_start,
            KeyframeRequestReason::QualityChange => &mut diag.quality_change,
            KeyframeRequestReason::Vp8Bounds => &mut diag.vp8_bounds,
            KeyframeRequestReason::H264Assembly => &mut diag.h264_assembly,
            KeyframeRequestReason::H265Assembly => &mut diag.h265_assembly,
            KeyframeRequestReason::AwaitKeyframe => &mut diag.await_keyframe,
            KeyframeRequestReason::ViewerFeedback => &mut diag.viewer_feedback,
            KeyframeRequestReason::Explicit => &mut diag.explicit,
        };
        match outcome {
            KeyframeRequestOutcome::Requested => counter.requests += 1,
            KeyframeRequestOutcome::Coalesced => counter.coalesced += 1,
            KeyframeRequestOutcome::WriteSucceeded => counter.write_succeeded += 1,
            KeyframeRequestOutcome::WriteFailed => counter.write_failed += 1,
            KeyframeRequestOutcome::Deferred => counter.deferred += 1,
        }
        inner.started
    }

    pub fn stage_snapshot(&self, now: Time) -> VideoStageSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stage
            .snapshot(now)
    }

    pub fn h264_reject_snapshot(&self) -> Option<VideoH264RejectDiagnostics> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .h264_rejects
            .clone()
    }

    pub fn keyframe_request_snapshot(&self) -> Option<VideoKeyframeRequestDiagnostics> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keyframe_requests
    }

    pub fn layer_snapshot(
        &self,
        rid: &str,
        dispatch: Option<&VideoIngressDispatch>,
        now: Time,
    ) -> VideoStreamLayerDiagnostics {
        let inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        VideoStreamLayerDiagnostics {
            dispatch: dispatch.map(|d| d.snapshot(now)),
            rid: rid.to_owned(),
            ssrc: inner.ssrc,
            started_at: unix_milli(inner.started),
            ingress: VideoStreamStageDiagnostics::from(inner.stage.snapshot(now)),
            h264_rejects: inner.h264_rejects.clone(),
            keyframe_requests: inner.keyframe_requests,
        }
    }
}

/// Wire-compatible stage diagnostics (`netproto.VideoStreamStageDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoStreamStageDiagnostics {
    pub packets: u64,
    pub bytes: u64,
    pub frames: u64,
    pub markers: u64,
    pub sample_ms: i64,
    pub age_ms: i64,
    pub stale: bool,
    pub fps: Option<f64>,
    pub bitrate_bps: Option<f64>,
}

impl From<VideoStageSnapshot> for VideoStreamStageDiagnostics {
    fn from(s: VideoStageSnapshot) -> Self {
        Self {
            packets: s.packets,
            bytes: s.bytes,
            frames: s.frames,
            markers: s.markers,
            sample_ms: s.sample_ms,
            age_ms: s.age_ms,
            stale: s.stale,
            fps: s.fps,
            bitrate_bps: s.bitrate_bps,
        }
    }
}

/// Per-layer video stream diagnostics (`netproto.VideoStreamLayerDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoStreamLayerDiagnostics {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dispatch: Option<VideoDispatchDiagnostics>,
    pub rid: String,
    pub ssrc: u32,
    pub started_at: i64,
    pub ingress: VideoStreamStageDiagnostics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub h264_rejects: Option<VideoH264RejectDiagnostics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keyframe_requests: Option<VideoKeyframeRequestDiagnostics>,
}

/// Forwarding stage diagnostics (`netproto.VideoStreamForwardDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoStreamForwardDiagnostics {
    pub source_ssrc: u32,
    pub rid: String,
    pub output_ssrc: u32,
    pub stage: VideoStreamStageDiagnostics,
}

/// Per-viewer stream diagnostics (`netproto.VideoStreamDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoStreamDiagnostics {
    pub publisher_id: String,
    pub slot: String,
    #[serde(with = "string_u64")]
    pub generation: u64,
    #[serde(with = "string_u64")]
    pub session: u64,
    pub sampled_at: i64,
    pub layers: Vec<VideoStreamLayerDiagnostics>,
    pub forwarding: Option<VideoStreamForwardDiagnostics>,
}

/// Operator viewer diagnostics (`netproto.VideoOperatorViewer`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoOperatorViewer {
    pub client_id: String,
    pub nickname: String,
    pub client_version: String,
    pub connection_state: String,
    #[serde(with = "string_u64")]
    pub session: u64,
    #[serde(with = "string_u64")]
    pub watch_revision: u64,
    #[serde(with = "string_u64")]
    pub watch_epoch: u64,
    pub watching: bool,
    pub output_exists: bool,
    pub output_active: bool,
    pub output_ssrc: u32,
    pub forwarding: Option<VideoStreamForwardDiagnostics>,
    pub pacer: Option<VideoPacerDiagnostics>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtx_repairs: Option<VideoRtxRepairDiagnostics>,
}

/// Operator publication diagnostics (`netproto.VideoOperatorPublication`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoOperatorPublication {
    pub publisher_id: String,
    pub publisher_nickname: String,
    pub publisher_version: String,
    pub slot: String,
    #[serde(with = "string_u64")]
    pub generation: u64,
    pub channel_id: i64,
    pub layers: Vec<VideoStreamLayerDiagnostics>,
    pub viewers: Vec<VideoOperatorViewer>,
    pub viewers_truncated: bool,
}

/// Operator-wide video diagnostics snapshot (`netproto.VideoOperatorDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VideoOperatorDiagnostics {
    pub sampled_at: i64,
    pub publications: Vec<VideoOperatorPublication>,
    pub truncated: bool,
}

mod string_u64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(v: &u64, s: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        s.serialize_str(&v.to_string())
    }

    pub fn deserialize<'de, D>(d: D) -> Result<u64, D::Error>
    where
        D: Deserializer<'de>,
    {
        let text = String::deserialize(d)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// Voice ingress diagnostics snapshot (`netproto.VoiceIngressDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceIngressDiagnostics {
    pub publication: String,
    pub ssrc: u32,
    pub started_at: i64,
    pub age_ms: i64,
    pub stale: bool,
    pub packets: u64,
    pub bytes: u64,
    pub sample_ms: f64,
    pub packets_per_second: Option<f64>,
    pub jitter_ms: f64,
    pub max_gap_ms: f64,
    pub burst_packets: u64,
}

/// Server-observed RTCP receiver report track (`netproto.VoiceServerTrack`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceServerTrack {
    pub ssrc: u32,
    pub publisher_id: String,
    pub slot: String,
    pub received_at: i64,
    pub age_ms: i64,
    pub stale: bool,
    pub packets_lost: i64,
    pub fraction_lost: f64,
    pub jitter_ms: f64,
}

/// Voice media path (`netproto.VoiceMediaPath`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceMediaPath {
    pub publisher_id: String,
    pub slot: String,
    pub output_ssrc: u32,
    pub ingress: Option<VoiceIngressDiagnostics>,
}

/// Voice transport diagnostics (`netproto.VoiceTransportDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VoiceTransportDiagnostics {
    pub connection_state: String,
    pub receiver_reports: Vec<VoiceServerTrack>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub paths: Vec<VoiceMediaPath>,
}

struct AudioIngressInner {
    token: u64,
    started: Time,
    first: Time,
    last: Time,
    window_at: Time,
    ssrc: u32,
    timestamp: u32,
    packets: u64,
    bytes: u64,
    window_packets: u64,
    bursts: u64,
    jitter: f64,
    max_gap: f64,
}

/// Live per-audio-publication RTP timing & jitter counter
/// (`voice_diagnostics.go:audioIngressDiagnostic`).
pub struct AudioIngressDiagnostic {
    inner: Mutex<AudioIngressInner>,
}

impl AudioIngressDiagnostic {
    pub fn new(token: u64, started: Time) -> Self {
        Self {
            inner: Mutex::new(AudioIngressInner {
                token,
                started,
                first: Time::default(),
                last: Time::default(),
                window_at: Time::default(),
                ssrc: 0,
                timestamp: 0,
                packets: 0,
                bytes: 0,
                window_packets: 0,
                bursts: 0,
                jitter: 0.0,
                max_gap: 0.0,
            }),
        }
    }

    pub fn observe(&self, packet: &RtpPacket, now: Time) {
        let mut d = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !d.last.is_zero() && packet.header.ssrc != d.ssrc {
            d.first = Time::default();
            d.last = Time::default();
            d.window_at = Time::default();
            d.packets = 0;
            d.bytes = 0;
            d.window_packets = 0;
            d.bursts = 0;
            d.jitter = 0.0;
            d.max_gap = 0.0;
            d.started = now;
        }
        if d.window_at.is_zero() || now.sub(d.window_at) >= 5 * SECOND {
            d.window_at = now;
            d.window_packets = 0;
            d.bursts = 0;
            d.max_gap = 0.0;
        }
        if !d.last.is_zero() {
            let arrival_ms = (now.sub(d.last) as f64) / (MILLISECOND as f64);
            let mut timestamp_delta = i64::from(packet.header.timestamp) - i64::from(d.timestamp);
            if timestamp_delta > i64::from(i32::MAX) {
                timestamp_delta -= 1i64 << 32;
            } else if timestamp_delta < i64::from(i32::MIN) {
                timestamp_delta += 1i64 << 32;
            }
            let rtp_ms = (timestamp_delta as f64) / 48.0;
            d.jitter += ((arrival_ms - rtp_ms).abs() - d.jitter) / 16.0;
            if arrival_ms > d.max_gap {
                d.max_gap = arrival_ms;
            }
            if (0.0..2.0).contains(&arrival_ms) {
                d.bursts += 1;
            }
        } else {
            d.first = now;
        }
        d.ssrc = packet.header.ssrc;
        d.timestamp = packet.header.timestamp;
        d.last = now;
        d.packets += 1;
        d.window_packets += 1;
        d.bytes += packet.marshal_size() as u64;
    }

    pub fn snapshot(&self, now: Time) -> Option<VoiceIngressDiagnostics> {
        let d = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if d.last.is_zero() {
            return None;
        }
        let age = (now.sub(d.last) / MILLISECOND).max(0);
        let sample_ms = ((d.last.sub(d.window_at) as f64) / (MILLISECOND as f64)).max(0.0);
        let packets_per_second = if sample_ms > 0.0 && d.window_packets > 1 {
            Some(((d.window_packets - 1) as f64) * 1000.0 / sample_ms)
        } else {
            None
        };
        Some(VoiceIngressDiagnostics {
            publication: d.token.to_string(),
            ssrc: d.ssrc,
            started_at: unix_milli(d.started),
            age_ms: age,
            stale: age > 15_000,
            packets: d.packets,
            bytes: d.bytes,
            sample_ms,
            packets_per_second,
            jitter_ms: d.jitter,
            max_gap_ms: d.max_gap,
            burst_packets: d.bursts,
        })
    }
}

/// Converts a raw RTCP [`ReceptionReport`] into [`VoiceServerTrack`]
/// (`voice_diagnostics.go:voiceReceiverReports`).
pub fn voice_server_track_from_report(
    publisher_id: &str,
    slot: &str,
    report: &ReceptionReport,
    received_at: Time,
    now: Time,
) -> VoiceServerTrack {
    let age = (now.sub(received_at) / MILLISECOND).max(0);
    let mut lost = i64::from(report.total_lost & 0x00ff_ffff);
    if (lost & 0x0080_0000) != 0 {
        lost -= 0x0100_0000;
    }
    VoiceServerTrack {
        ssrc: report.ssrc,
        publisher_id: publisher_id.to_owned(),
        slot: slot.to_owned(),
        received_at: unix_milli(received_at),
        age_ms: age,
        stale: age > 15_000,
        packets_lost: lost,
        fraction_lost: f64::from(report.fraction_lost) / 256.0,
        jitter_ms: f64::from(report.jitter) / 48.0,
    }
}

/// Error returned when a stream route or timing session is unavailable or has
/// changed (`stream_operator_route.go:ErrStreamRouteUnavailable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamRouteUnavailableError;

impl fmt::Display for StreamRouteUnavailableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "stream route unavailable or changed")
    }
}

impl std::error::Error for StreamRouteUnavailableError {}

/// Validated ICE candidate endpoint for loopback operator route diagnostics
/// (`stream_operator_route.go:StreamRouteCandidate`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRouteCandidate {
    pub component: u16,
    pub address: String,
    pub port: u16,
    pub protocol: String,
    #[serde(rename = "type")]
    pub kind: String,
}

/// Operator stream route snapshot (`stream_operator_route.go:StreamRouteDiagnostics`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamRouteDiagnostics {
    pub sampled_at: i64,
    pub publisher_id: String,
    pub slot: String,
    #[serde(with = "string_u64")]
    pub generation: u64,
    pub channel_id: i64,
    pub ssrc: u32,
    pub rid: String,
    pub ingress_started_at: i64,
    pub peer_id: String,
    pub route_token: String,
    pub local: StreamRouteCandidate,
    pub remote: StreamRouteCandidate,
}

/// Selected ICE route identity captured from a peer (`selectedStreamRoute`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelectedStreamRoute {
    pub peer_id: String,
    pub local_ufrag: String,
    pub remote_ufrag: String,
    pub local: StreamRouteCandidate,
    pub remote: StreamRouteCandidate,
}

/// Validates a raw ICE candidate tuple for operator route reporting
/// (`stream_operator_route.go:streamRouteCandidate`).
pub fn validate_stream_route_candidate(
    component: u16,
    address: &str,
    port: u16,
    protocol: &str,
    kind: &str,
) -> Option<StreamRouteCandidate> {
    if (component != 1 && component != 2) || port == 0 {
        return None;
    }
    let ip: IpAddr = address.parse().ok()?;
    if ip.is_unspecified() || ip.is_multicast() {
        return None;
    }
    if protocol != "udp" && protocol != "tcp" {
        return None;
    }
    if !matches!(kind, "host" | "srflx" | "prflx" | "relay") {
        return None;
    }
    Some(StreamRouteCandidate {
        component,
        address: ip.to_string(),
        port,
        protocol: protocol.to_owned(),
        kind: kind.to_owned(),
    })
}

/// Computes the SHA-256 hex route token matching Go's `streamRoute` JSON
/// identity encoding (only username fragments are hashed, never passwords).
pub fn compute_stream_route_token(
    request: &StreamRouteRequest,
    route: &SelectedStreamRoute,
) -> String {
    let payload = (
        &request.publisher_id,
        &request.slot,
        request.generation,
        request.ssrc,
        &route.peer_id,
        &route.local_ufrag,
        &route.remote_ufrag,
        &route.local,
        &route.remote,
    );
    let raw = serde_json::to_vec(&payload).unwrap_or_default();
    let digest = Sha256::digest(&raw);
    let mut hex = String::with_capacity(64);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for b in digest {
        hex.push(HEX[usize::from(b >> 4)] as char);
        hex.push(HEX[usize::from(b & 0x0f)] as char);
    }
    hex
}

/// Validates a [`StreamRouteRequest`] against two consecutive reads of the
/// selected ICE route and computes [`StreamRouteDiagnostics`] (`streamRoute`).
pub fn evaluate_stream_route<F>(
    request: &StreamRouteRequest,
    channel_id: i64,
    rid: &str,
    ingress_started_at: i64,
    now: Time,
    mut read_route: F,
) -> Result<StreamRouteDiagnostics, StreamRouteUnavailableError>
where
    F: FnMut() -> Result<SelectedStreamRoute, StreamRouteUnavailableError>,
{
    if request.publisher_id.is_empty()
        || (request.slot != SLOT_CAM && request.slot != SLOT_SCREEN)
        || request.generation == 0
        || request.ssrc == 0
        || channel_id <= 0
    {
        return Err(StreamRouteUnavailableError);
    }
    let first = read_route()?;
    let second = read_route()?;
    if first != second
        || first.peer_id.is_empty()
        || first.local_ufrag.is_empty()
        || first.remote_ufrag.is_empty()
        || first.local.protocol != first.remote.protocol
    {
        return Err(StreamRouteUnavailableError);
    }
    let token = compute_stream_route_token(request, &first);
    if !request.route_token.is_empty() && request.route_token != token {
        return Err(StreamRouteUnavailableError);
    }
    Ok(StreamRouteDiagnostics {
        sampled_at: unix_milli(now),
        publisher_id: request.publisher_id.clone(),
        slot: request.slot.clone(),
        generation: request.generation,
        channel_id,
        ssrc: request.ssrc,
        rid: rid.to_owned(),
        ingress_started_at,
        peer_id: first.peer_id,
        route_token: token,
        local: first.local,
        remote: first.remote,
    })
}

/// Single-slot operator timing diagnostic coordinator (`stream_operator_timing.go`).
#[derive(Default)]
pub struct StreamTimingCoordinator {
    active: Mutex<Option<Arc<UpstreamTimingSession>>>,
}

impl StreamTimingCoordinator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn current(&self) -> Option<Arc<UpstreamTimingSession>> {
        self.active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Executes `"arm"`, `"read"`, or `"stop"` actions (`streamTiming`).
    pub fn handle_action<R>(
        &self,
        request: StreamTimingRequest,
        action: &str,
        now: Time,
        mut resolve_route: R,
    ) -> Result<StreamTimingDiagnostics, StreamRouteUnavailableError>
    where
        R: FnMut(
            &StreamRouteRequest,
        ) -> Result<StreamRouteDiagnostics, StreamRouteUnavailableError>,
    {
        if request.route.route_token.is_empty()
            || request.peer_id.is_empty()
            || request.ingress_started_at <= 0
        {
            return Err(StreamRouteUnavailableError);
        }
        let existing = self.current();
        if action != "arm" {
            let session = existing.ok_or(StreamRouteUnavailableError)?;
            if session.scope() != request {
                return Err(StreamRouteUnavailableError);
            }
            match action {
                "stop" => session.stop("operator_stopped", now),
                "read" => {
                    let matches = resolve_route(&request.route).is_ok_and(|route| {
                        route.peer_id == request.peer_id
                            && route.ingress_started_at == request.ingress_started_at
                    });
                    session.record_route_end(matches, now);
                    if !matches {
                        session.stop("route_changed", now);
                    }
                }
                _ => return Err(StreamRouteUnavailableError),
            }
            return Ok(session.snapshot(now));
        }

        if existing.is_some() {
            return Err(StreamRouteUnavailableError);
        }
        let route = resolve_route(&request.route)?;
        if route.peer_id != request.peer_id
            || route.ingress_started_at != request.ingress_started_at
        {
            return Err(StreamRouteUnavailableError);
        }
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return Err(StreamRouteUnavailableError);
        }
        let session = Arc::new(UpstreamTimingSession::new(request, now, true));
        *active = Some(Arc::clone(&session));
        Ok(session.snapshot(now))
    }

    /// Stops and clears the active session on remote stream unbind (`UnbindRemoteStream`).
    pub fn on_unbind_remote_stream(&self, ssrc: u32, now: Time) {
        if let Some(session) = self.current()
            && session.scope().route.ssrc == ssrc
        {
            session.stop("stream_unbound", now);
        }
    }

    /// Expires and removes the active session after the retention window.
    pub fn expire_and_clear(&self, session: &Arc<UpstreamTimingSession>) {
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        session.expire();
        if active.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, session)) {
            *active = None;
        }
    }
}
