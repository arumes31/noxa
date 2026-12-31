//! Voice telemetry and video stream diagnostics validation
//! (port of `internal/netproto/voice_diagnostics.go` and `stream_diagnostics.go`).

use std::collections::HashSet;

use crate::wire_json::wire_struct;

pub const CAPABILITY_STREAM_DIAGNOSTICS: &str = "stream_diagnostics_v1";
pub const CAPABILITY_VOICE_TELEMETRY: &str = "voice-telemetry-v1";
pub const CAPABILITY_STREAM_SOURCE_QUALITY: &str = "stream_source_quality_v1";
pub const CAPABILITY_STREAM_CODEC: &str = "stream_single_codec_v1";
pub const CAPABILITY_STREAM_HEVC: &str = "stream_hevc_v1";
pub const CAPABILITY_STREAM_CODEC_REFRESH: &str = "stream_codec_refresh_v1";
pub const CAPABILITY_STREAM_RECEIVER_RECOVERY: &str = "stream_receiver_recovery_v1";
pub const MAX_VOICE_DIAGNOSTIC_TRACKS: usize = 64;
pub const MAX_VOICE_TELEMETRY_BYTES: usize = 32 * 1024;
pub const MAX_VIDEO_OPERATOR_PUBLICATIONS: usize = 32;
pub const MAX_VIDEO_OPERATOR_VIEWERS: usize = 32;

const MAX_SAFE_F64: f64 = 9_007_199_254_740_991.0;

fn diagnostic_text(s: &str, maximum: usize) -> bool {
    s.len() <= maximum && !s.contains(['\0', '\r', '\n', '\t'])
}

/// Printable ASCII client version metadata, bounded to 100 bytes.
pub fn valid_client_version(s: &str) -> bool {
    s.len() <= 100 && s.chars().all(|c| (' '..='~').contains(&c))
}

fn diagnostic_number(n: Option<f64>, low: f64, high: f64) -> bool {
    n.is_none_or(|v| v.is_finite() && v >= low && v <= high)
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoSenderDiagnostics {
    pub ssrc: u32,
    pub rid: String,
    pub slot: String,
    pub generation: u64,
    pub sample_ms: Option<f64>,
    pub requested_fps: Option<f64>,
    pub settings_fps: Option<f64>,
    pub capture_width: Option<f64>,
    pub capture_height: Option<f64>,
    pub capture_fps: Option<f64>,
    pub encoded_fps: Option<f64>,
    pub sent_fps: Option<f64>,
    pub reported_fps: Option<f64>,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub bitrate_bps: Option<f64>,
    pub target_bitrate_bps: Option<f64>,
    pub available_outgoing_bitrate_bps: Option<f64>,
    pub transport_rtt_ms: Option<f64>,
    pub remote_rtt_ms: Option<f64>,
    pub remote_fraction_lost: Option<f64>,
    pub encoding_max_bitrate_bps: Option<f64>,
    pub encoding_active: Option<bool>,
    pub bandwidth_limited_ms: Option<f64>,
    pub cpu_limited_ms: Option<f64>,
    pub retransmit_bitrate_bps: Option<f64>,
    pub retransmit_percent: Option<f64>,
    pub frame_bytes: Option<f64>,
    pub encode_ms: Option<f64>,
    pub send_delay_ms: Option<f64>,
    pub quality_reason: String,
    pub codec: String,
    pub encoder_implementation: String,
    pub power_efficient: Option<bool>,
    pub frames_encoded: Option<f64>,
    pub frames_sent: Option<f64>,
    pub key_frames: Option<f64>,
    pub key_frames_delta: Option<f64>,
    pub packets_sent: Option<f64>,
    pub bytes_sent: Option<f64>,
    pub retransmitted_packets: Option<f64>,
    pub retransmitted_bytes: Option<f64>,
    pub encoder_vendor: String,
    pub capture_backend: String,
}

impl VideoSenderDiagnostics {
    pub fn valid(&self) -> bool {
        if self.ssrc == 0 || self.generation == 0 || (self.slot != "screen" && self.slot != "cam") {
            return false;
        }
        if !matches!(self.rid.as_str(), "" | "q" | "h" | "f") {
            return false;
        }
        if !matches!(
            self.quality_reason.as_str(),
            "" | "unknown" | "none" | "cpu" | "bandwidth" | "other"
        ) {
            return false;
        }
        if !matches!(
            self.codec.as_str(),
            "" | "unknown" | "video/vp8" | "video/vp9" | "video/h264" | "video/h265" | "video/av1"
        ) {
            return false;
        }
        if !matches!(
            self.encoder_vendor.as_str(),
            "" | "nvidia" | "amd" | "intel"
        ) {
            return false;
        }
        if !matches!(self.capture_backend.as_str(), "" | "native" | "browser") {
            return false;
        }
        if !matches!(
            self.encoder_implementation.as_str(),
            "" | "unknown"
                | "libvpx"
                | "libaom"
                | "openh264"
                | "ExternalEncoder"
                | "MediaFoundationVideoEncoder"
                | "VideoToolbox"
        ) {
            return false;
        }
        for n in [
            self.requested_fps,
            self.settings_fps,
            self.capture_fps,
            self.encoded_fps,
            self.sent_fps,
            self.reported_fps,
        ] {
            if !diagnostic_number(n, 0.0, 240.0) {
                return false;
            }
        }
        for n in [
            self.sample_ms,
            self.encode_ms,
            self.send_delay_ms,
            self.transport_rtt_ms,
            self.remote_rtt_ms,
        ] {
            if !diagnostic_number(n, 0.0, 60_000.0) {
                return false;
            }
        }
        for n in [self.width, self.height] {
            if !diagnostic_number(n, 0.0, 16_384.0) {
                return false;
            }
        }
        for n in [self.capture_width, self.capture_height] {
            if let Some(v) = n
                && (!diagnostic_number(Some(v), 1.0, 16_384.0) || v.trunc() != v)
            {
                return false;
            }
        }
        for n in [
            self.frames_encoded,
            self.frames_sent,
            self.key_frames,
            self.key_frames_delta,
            self.packets_sent,
            self.bytes_sent,
            self.retransmitted_packets,
            self.retransmitted_bytes,
        ] {
            if !diagnostic_number(n, 0.0, MAX_SAFE_F64) {
                return false;
            }
        }
        for n in [
            self.bitrate_bps,
            self.target_bitrate_bps,
            self.available_outgoing_bitrate_bps,
            self.encoding_max_bitrate_bps,
            self.retransmit_bitrate_bps,
            self.frame_bytes,
        ] {
            if !diagnostic_number(n, 0.0, 1_000_000_000.0) {
                return false;
            }
        }
        if let (Some(kf), Some(fe)) = (self.key_frames, self.frames_encoded)
            && kf > fe
        {
            return false;
        }
        if let (Some(rb), Some(bs)) = (self.retransmitted_bytes, self.bytes_sent)
            && rb > bs
        {
            return false;
        }
        if let (Some(rp), Some(ps)) = (self.retransmitted_packets, self.packets_sent)
            && rp > ps
        {
            return false;
        }
        let mut limited_ms = 0.0f64;
        for v in [self.bandwidth_limited_ms, self.cpu_limited_ms]
            .into_iter()
            .flatten()
        {
            let Some(sample) = self.sample_ms else {
                return false;
            };
            if sample <= 0.0 || !diagnostic_number(Some(v), 0.0, sample) {
                return false;
            }
            limited_ms += v;
        }
        if let Some(sample) = self.sample_ms
            && limited_ms > sample
        {
            return false;
        }
        diagnostic_number(self.retransmit_percent, 0.0, 100.0)
            && diagnostic_number(self.remote_fraction_lost, 0.0, 1.0)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceIceTransport {
    pub protocol: String,
    pub local_candidate: String,
    pub remote_candidate: String,
    pub relay_protocol: String,
}

impl VoiceIceTransport {
    pub fn valid(&self) -> bool {
        let protocol =
            |s: &str, relay: bool| matches!(s, "unknown" | "udp" | "tcp") || (relay && s == "tls");
        let candidate = |s: &str| matches!(s, "unknown" | "host" | "srflx" | "prflx" | "relay");
        protocol(&self.protocol, false)
            && protocol(&self.relay_protocol, true)
            && candidate(&self.local_candidate)
            && candidate(&self.remote_candidate)
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceSenderDiagnostics {
    pub ssrc: u32,
    pub sample_ms: Option<f64>,
    pub packets_sent: Option<f64>,
    pub bytes_sent: Option<f64>,
    pub packets_per_second: Option<f64>,
    pub bitrate_bps: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceReceiverDiagnostics {
    pub ssrc: Option<u32>,
    pub track_id: String,
    pub publisher_id: String,
    pub codec: String,
    pub sample_ms: Option<f64>,
    pub packets_received: Option<f64>,
    pub packets_lost: Option<f64>,
    pub packets_discarded: Option<f64>,
    pub discard_percent: Option<f64>,
    pub bytes_received: Option<f64>,
    pub total_samples: Option<f64>,
    pub concealed_samples: Option<f64>,
    pub concealment_events: Option<f64>,
    pub silent_concealed_samples: Option<f64>,
    pub accelerated_samples: Option<f64>,
    pub decelerated_samples: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub loss_percent: Option<f64>,
    pub concealment_percent: Option<f64>,
    pub silent_concealment_percent: Option<f64>,
    pub non_silent_concealment_percent: Option<f64>,
    pub acceleration_percent: Option<f64>,
    pub deceleration_percent: Option<f64>,
    pub buffer_ms: Option<f64>,
    pub buffer_target_ms: Option<f64>,
    pub buffer_minimum_ms: Option<f64>,
    pub audio_level: Option<f64>,
    pub audio_active: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceTelemetry {
    pub session_id: String,
    pub truncated: bool,
    pub channel_id: i64,
    pub client_version: String,
    pub connection_state: String,
    pub output_state: String,
    pub output_latency_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    pub muted: bool,
    pub deafened: bool,
    pub volume: i64,
    pub voice_limiter: bool,
    pub gain_normalize: bool,
    pub tracks: Vec<VoiceReceiverDiagnostics>,
    pub transport: Option<VoiceIceTransport>,
    pub senders: Vec<VoiceSenderDiagnostics>,
    pub video_senders: Vec<VideoSenderDiagnostics>,
}

impl VoiceTelemetry {
    pub fn valid(&self) -> bool {
        if self.session_id.len() > 64
            || !self
                .session_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-')
        {
            return false;
        }
        if self.channel_id < 1
            || !(0..=200).contains(&self.volume)
            || self.tracks.len() > MAX_VOICE_DIAGNOSTIC_TRACKS
            || !diagnostic_text(&self.client_version, 100)
        {
            return false;
        }
        if !matches!(
            self.connection_state.as_str(),
            "new" | "connecting" | "connected" | "disconnected" | "failed" | "closed"
        ) {
            return false;
        }
        if !matches!(
            self.output_state.as_str(),
            "unavailable" | "running" | "suspended" | "interrupted" | "closed"
        ) {
            return false;
        }
        if !diagnostic_number(self.rtt_ms, 0.0, 60_000.0)
            || !diagnostic_number(self.output_latency_ms, 0.0, 60_000.0)
        {
            return false;
        }
        if self.transport.as_ref().is_some_and(|t| !t.valid()) {
            return false;
        }
        if self.senders.len() > 8 || self.video_senders.len() > 8 {
            return false;
        }
        let mut senders = HashSet::new();
        for sender in &self.senders {
            if sender.ssrc == 0
                || !senders.insert(sender.ssrc)
                || !diagnostic_number(sender.sample_ms, 0.0, 60_000.0)
                || !diagnostic_number(sender.packets_sent, 0.0, MAX_SAFE_F64)
                || !diagnostic_number(sender.bytes_sent, 0.0, MAX_SAFE_F64)
                || !diagnostic_number(sender.packets_per_second, 0.0, 1_000_000.0)
                || !diagnostic_number(sender.bitrate_bps, 0.0, 1_000_000_000.0)
            {
                return false;
            }
        }
        let mut video_senders = HashSet::new();
        for sender in &self.video_senders {
            if !sender.valid() || !video_senders.insert(sender.ssrc) {
                return false;
            }
        }
        let mut seen = HashSet::new();
        for t in &self.tracks {
            if t.ssrc == Some(0) {
                return false;
            }
            if t.track_id.is_empty()
                || !diagnostic_text(&t.track_id, 160)
                || !diagnostic_text(&t.publisher_id, 80)
                || !diagnostic_text(&t.codec, 40)
                || !seen.insert(t.track_id.as_str())
            {
                return false;
            }
            for n in [
                t.packets_received,
                t.packets_discarded,
                t.bytes_received,
                t.total_samples,
                t.concealed_samples,
                t.concealment_events,
                t.silent_concealed_samples,
                t.accelerated_samples,
                t.decelerated_samples,
            ] {
                if !diagnostic_number(n, 0.0, MAX_SAFE_F64) {
                    return false;
                }
            }
            if !diagnostic_number(t.packets_lost, -MAX_SAFE_F64, MAX_SAFE_F64) {
                return false;
            }
            for n in [
                t.sample_ms,
                t.jitter_ms,
                t.buffer_ms,
                t.buffer_target_ms,
                t.buffer_minimum_ms,
            ] {
                if !diagnostic_number(n, 0.0, 60_000.0) {
                    return false;
                }
            }
            for n in [
                t.loss_percent,
                t.discard_percent,
                t.concealment_percent,
                t.silent_concealment_percent,
                t.non_silent_concealment_percent,
                t.acceleration_percent,
                t.deceleration_percent,
            ] {
                if !diagnostic_number(n, 0.0, 100.0) {
                    return false;
                }
            }
            if !diagnostic_number(t.audio_level, 0.0, 1.0) {
                return false;
            }
            if let (Some(silent), Some(concealed)) =
                (t.silent_concealed_samples, t.concealed_samples)
                && silent > concealed
            {
                return false;
            }
            if let (Some(disc), Some(recv)) = (t.packets_discarded, t.packets_received)
                && disc > recv
            {
                return false;
            }
        }
        true
    }
}

// --- Remaining stream_diagnostics.go, video_stream.go, video_operator_diagnostics.go,
//     video_rtx_repair_diagnostics.go, video_upstream_feedback.go,
//     video_upstream_read_timing.go, voice_diagnostics.go structs ---

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoSenderReport {
    pub received_at: i64,
    pub age_ms: i64,
    pub stale: bool,
    pub rows: Vec<VideoSenderDiagnostics>,
}

#[derive(Debug, Clone, Default, PartialEq)]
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoH264RejectDiagnostics {
    pub malformed: u64,
    pub capacity: u64,
    pub discontinuity: u64,
    pub idle: u64,
    pub age: u64,
    pub discontinuity_masks: Option<[u64; 7]>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoKeyframeRequestCounters {
    pub requests: u64,
    pub coalesced: u64,
    pub write_succeeded: u64,
    pub write_failed: u64,
    pub deferred: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoDispatchDiagnostics {
    pub queued_packets: i64,
    pub queued_bytes: i64,
    pub oldest_queued_ms: i64,
    pub max_wait_ms: i64,
    pub overflow_drops: u64,
    pub expiry_drops: u64,
    pub cancelled_packets: u64,
    pub recovery_drops: u64,
    pub discontinuities: u64,
    pub callback_active: bool,
    pub callback_age_ms: i64,
    pub max_callback_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStreamLayerDiagnostics {
    pub dispatch: Option<VideoDispatchDiagnostics>,
    pub rid: String,
    pub ssrc: u32,
    pub started_at: i64,
    pub ingress: VideoStreamStageDiagnostics,
    pub h264_rejects: Option<VideoH264RejectDiagnostics>,
    pub keyframe_requests: Option<VideoKeyframeRequestDiagnostics>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStreamForwardDiagnostics {
    pub source_ssrc: u32,
    pub rid: String,
    pub output_ssrc: u32,
    pub stage: VideoStreamStageDiagnostics,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStreamDiagnostics {
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub session: u64,
    pub sampled_at: i64,
    pub sender_report: Option<VideoSenderReport>,
    pub layers: Vec<VideoStreamLayerDiagnostics>,
    pub forwarding: Option<VideoStreamForwardDiagnostics>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoStreamControl {
    pub encrypted_codecs: String,
    pub action: String,
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub revision: u64,
    pub session: u64,
    pub active: bool,
    pub jpeg: Vec<u8>,
    pub quality_mode: String,
    pub codecs: Vec<String>,
    pub hevc_level_id: u8,
    pub codec_revision: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VideoStream {
    pub watch_revision: u64,
    pub viewer_count: Option<i64>,
    pub viewers: Vec<String>,
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub preview_at: i64,
    pub quality_mode: String,
    pub codec: String,
    pub hevc_level_id: u8,
    pub codec_revision: u64,
    pub upload_active: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoStreamResult {
    pub action: String,
    pub publisher_id: String,
    pub slot: String,
    pub generation: u64,
    pub revision: u64,
    pub session: u64,
    pub active: bool,
    pub streams: Vec<VideoStream>,
    pub jpeg: Vec<u8>,
    pub preview_at: i64,
    pub diagnostics: Option<VideoStreamDiagnostics>,
    pub quality_mode: String,
    pub codec: String,
    pub hevc_level_id: u8,
    pub codec_revision: u64,
    pub upload_active: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoRtxRepairDiagnostics {
    pub first_repairs: u64,
    pub repeat_repairs: u64,
    pub repeat_gap_histogram: [u64; 7],
    pub max_repeat_gap_us: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoUpstreamTwccDispatchDiagnostics {
    pub closed: bool,
    pub accepted: u64,
    pub written: u64,
    pub write_errors: u64,
    pub dropped_overflow: u64,
    pub dropped_expired: u64,
    pub dropped_closed: u64,
    pub rejected_oversize: u64,
    pub rejected_invalid: u64,
    pub queued_batches: i64,
    pub queued_bytes: i64,
    pub oldest_age_ms: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoUpstreamFeedbackDiagnostics {
    pub started_at: i64,
    pub sample_ms: i64,
    pub closed: bool,
    pub attempts: u64,
    pub completed_writes: u64,
    pub reports: u64,
    pub reported_packets: u64,
    pub write_errors: u64,
    pub duration_total_us: u64,
    pub duration_max_us: u64,
    pub duration_histogram: [u64; 8],
    pub last_attempt_age_us: Option<i64>,
    pub last_attempt_gap_us: Option<i64>,
    pub max_attempt_gap_us: u64,
    pub in_flight: u64,
    pub in_flight_oldest_age_us: Option<i64>,
    pub in_flight_age_unknown: bool,
    pub in_flight_overflow: u64,
    pub dispatch: Option<VideoUpstreamTwccDispatchDiagnostics>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoUpstreamReadTimingDiagnostics {
    pub started_at: i64,
    pub sample_ms: i64,
    pub closed: bool,
    pub sample_every: u64,
    pub read_calls: u64,
    pub sampled_calls: u64,
    pub completed_samples: u64,
    pub read_errors: u64,
    pub missing_inner: u64,
    pub invalid_token: u64,
    pub duration_total_us: u64,
    pub duration_max_us: u64,
    pub duration_histogram: [u64; 8],
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoTerminalDropReasons {
    pub unclassified: u64,
    pub missing_binding: u64,
    pub invalid_ticket: u64,
    pub missing_ticket: u64,
    pub inactive_stream: u64,
    pub expired_ticket: u64,
    pub policy_busy: u64,
    pub policy_revision: u64,
    pub scope_declined: u64,
    pub guard_declined: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoTerminalDropDiagnostics {
    pub primary: VideoTerminalDropReasons,
    pub rtx: VideoTerminalDropReasons,
    pub padding: VideoTerminalDropReasons,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VideoPacerDiagnostics {
    pub target_bitrate_bps: i64,
    pub queued_packets: i64,
    pub queued_bytes: i64,
    pub oldest_age_ms: i64,
    pub dropped_queue_full: u64,
    pub dropped_expired: u64,
    pub dropped_retired: u64,
    pub dropped_scope: u64,
    pub terminal_drops: Option<VideoTerminalDropDiagnostics>,
    pub coalesced_repairs: u64,
    pub sent_packets: u64,
    pub sent_bytes: u64,
    pub final_write_failures: u64,
    pub feedback_reports: u64,
    pub feedback_age_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoOperatorViewer {
    pub client_id: String,
    pub nickname: String,
    pub client_version: String,
    pub connection_state: String,
    pub session: u64,
    pub watch_revision: u64,
    pub watch_epoch: u64,
    pub watching: bool,
    pub output_exists: bool,
    pub output_active: bool,
    pub output_ssrc: u32,
    pub forwarding: Option<VideoStreamForwardDiagnostics>,
    pub pacer: Option<VideoPacerDiagnostics>,
    pub rtx_repairs: Option<VideoRtxRepairDiagnostics>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoOperatorPublication {
    pub upstream_feedback: Option<VideoUpstreamFeedbackDiagnostics>,
    pub upstream_read_timing: Option<VideoUpstreamReadTimingDiagnostics>,
    pub publisher_id: String,
    pub publisher_nickname: String,
    pub publisher_version: String,
    pub slot: String,
    pub generation: u64,
    pub channel_id: i64,
    pub layers: Vec<VideoStreamLayerDiagnostics>,
    pub sender_report: Option<VideoSenderReport>,
    pub viewers: Vec<VideoOperatorViewer>,
    pub viewers_truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoOperatorDiagnostics {
    pub sampled_at: i64,
    pub publications: Vec<VideoOperatorPublication>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceClientReport {
    pub received_at: i64,
    pub age_ms: i64,
    pub stale: bool,
    pub report: VoiceTelemetry,
}

#[derive(Debug, Clone, Default, PartialEq)]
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

#[derive(Debug, Clone, Default, PartialEq)]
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

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceMediaPath {
    pub publisher_id: String,
    pub slot: String,
    pub output_ssrc: u32,
    pub ingress: Option<VoiceIngressDiagnostics>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceTransportDiagnostics {
    pub connection_state: String,
    pub receiver_reports: Vec<VoiceServerTrack>,
    pub paths: Vec<VoiceMediaPath>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceHistoryPoint {
    pub observed_at: i64,
    pub track_count: i64,
    pub loss_percent: Option<f64>,
    pub discard_percent: Option<f64>,
    pub concealment_percent: Option<f64>,
    pub buffer_ms: Option<f64>,
    pub rtt_ms: Option<f64>,
    pub output_state: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceCorrelatedPath {
    pub publisher_id: String,
    pub slot: String,
    pub output_ssrc: u32,
    pub ingress: Option<VoiceIngressDiagnostics>,
    pub sender: Option<VoiceSenderDiagnostics>,
    pub sender_age_ms: Option<i64>,
    pub receiver: Option<VoiceReceiverDiagnostics>,
    pub feedback: Option<VoiceServerTrack>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct VoiceDiagnostics {
    pub client_version: String,
    pub server_version: String,
    pub observed_at: i64,
    pub client_id: String,
    pub nickname: String,
    pub channel_id: i64,
    pub ping_ms: i64,
    pub client_report: Option<VoiceClientReport>,
    pub transport: Option<VoiceTransportDiagnostics>,
    pub history: Vec<VoiceHistoryPoint>,
    pub paths: Vec<VoiceCorrelatedPath>,
}

// --- WireEncode / WireDecode ---

wire_struct!(VideoSenderDiagnostics {
    ssrc: "ssrc",
    rid: "rid",
    slot: "slot",
    generation: "generation"(str_u64),
    sample_ms: "sample_ms",
    requested_fps: "requested_fps",
    settings_fps: "settings_fps",
    capture_width: "capture_width",
    capture_height: "capture_height",
    capture_fps: "capture_fps",
    encoded_fps: "encoded_fps",
    sent_fps: "sent_fps",
    reported_fps: "reported_fps",
    width: "width",
    height: "height",
    bitrate_bps: "bitrate_bps",
    target_bitrate_bps: "target_bitrate_bps",
    available_outgoing_bitrate_bps: "available_outgoing_bitrate_bps",
    transport_rtt_ms: "transport_rtt_ms",
    remote_rtt_ms: "remote_rtt_ms",
    remote_fraction_lost: "remote_fraction_lost",
    encoding_max_bitrate_bps: "encoding_max_bitrate_bps",
    encoding_active: "encoding_active",
    bandwidth_limited_ms: "bandwidth_limited_ms",
    cpu_limited_ms: "cpu_limited_ms",
    retransmit_bitrate_bps: "retransmit_bitrate_bps",
    retransmit_percent: "retransmit_percent",
    frame_bytes: "frame_bytes",
    encode_ms: "encode_ms",
    send_delay_ms: "send_delay_ms",
    quality_reason: "quality_reason",
    codec: "codec",
    encoder_implementation: "encoder_implementation",
    power_efficient: "power_efficient",
    frames_encoded: "frames_encoded",
    frames_sent: "frames_sent",
    key_frames: "key_frames",
    key_frames_delta: "key_frames_delta",
    packets_sent: "packets_sent",
    bytes_sent: "bytes_sent",
    retransmitted_packets: "retransmitted_packets",
    retransmitted_bytes: "retransmitted_bytes",
    encoder_vendor: "encoder_vendor"(omit),
    capture_backend: "capture_backend"(omit),
});

wire_struct!(VoiceIceTransport {
    protocol: "protocol",
    local_candidate: "local_candidate",
    remote_candidate: "remote_candidate",
    relay_protocol: "relay_protocol",
});

wire_struct!(VoiceSenderDiagnostics {
    ssrc: "ssrc",
    sample_ms: "sample_ms",
    packets_sent: "packets_sent",
    bytes_sent: "bytes_sent",
    packets_per_second: "packets_per_second",
    bitrate_bps: "bitrate_bps",
});

wire_struct!(VoiceReceiverDiagnostics {
    ssrc: "ssrc"(omit),
    track_id: "track_id",
    publisher_id: "publisher_id",
    codec: "codec",
    sample_ms: "sample_ms",
    packets_received: "packets_received",
    packets_lost: "packets_lost",
    packets_discarded: "packets_discarded"(omit),
    discard_percent: "discard_percent"(omit),
    bytes_received: "bytes_received",
    total_samples: "total_samples",
    concealed_samples: "concealed_samples",
    concealment_events: "concealment_events",
    silent_concealed_samples: "silent_concealed_samples"(omit),
    accelerated_samples: "accelerated_samples"(omit),
    decelerated_samples: "decelerated_samples"(omit),
    jitter_ms: "jitter_ms",
    loss_percent: "loss_percent",
    concealment_percent: "concealment_percent",
    silent_concealment_percent: "silent_concealment_percent"(omit),
    non_silent_concealment_percent: "non_silent_concealment_percent"(omit),
    acceleration_percent: "acceleration_percent"(omit),
    deceleration_percent: "deceleration_percent"(omit),
    buffer_ms: "buffer_ms",
    buffer_target_ms: "buffer_target_ms",
    buffer_minimum_ms: "buffer_minimum_ms"(omit),
    audio_level: "audio_level",
    audio_active: "audio_active"(omit),
});

wire_struct!(VoiceTelemetry {
    session_id: "session_id"(omit),
    truncated: "truncated"(omit),
    channel_id: "channel_id",
    client_version: "client_version",
    connection_state: "connection_state",
    output_state: "output_state",
    output_latency_ms: "output_latency_ms",
    rtt_ms: "rtt_ms",
    muted: "muted",
    deafened: "deafened",
    volume: "volume",
    voice_limiter: "voice_limiter",
    gain_normalize: "gain_normalize",
    tracks: "tracks",
    transport: "transport"(omit),
    senders: "senders"(omit),
    video_senders: "video_senders"(omit),
});

wire_struct!(VideoSenderReport {
    received_at: "received_at",
    age_ms: "age_ms",
    stale: "stale",
    rows: "rows",
});

wire_struct!(VideoStreamStageDiagnostics {
    packets: "packets",
    bytes: "bytes",
    frames: "frames",
    markers: "markers",
    sample_ms: "sample_ms",
    age_ms: "age_ms",
    stale: "stale",
    fps: "fps",
    bitrate_bps: "bitrate_bps",
});

wire_struct!(VideoH264RejectDiagnostics {
    malformed: "malformed",
    capacity: "capacity",
    discontinuity: "discontinuity",
    idle: "idle",
    age: "age",
    discontinuity_masks: "discontinuity_masks"(omit),
});

wire_struct!(VideoKeyframeRequestCounters {
    requests: "requests",
    coalesced: "coalesced",
    write_succeeded: "write_succeeded",
    write_failed: "write_failed",
    deferred: "deferred"(omit),
});

wire_struct!(VideoKeyframeRequestDiagnostics {
    consumer_start: "consumer_start",
    recording_source: "recording_source",
    watch_start: "watch_start",
    quality_change: "quality_change",
    vp8_bounds: "vp8_bounds",
    h264_assembly: "h264_assembly",
    h265_assembly: "h265_assembly",
    await_keyframe: "await_keyframe",
    viewer_feedback: "viewer_feedback",
    explicit: "explicit",
});

wire_struct!(VideoDispatchDiagnostics {
    queued_packets: "queued_packets",
    queued_bytes: "queued_bytes",
    oldest_queued_ms: "oldest_queued_ms",
    max_wait_ms: "max_wait_ms",
    overflow_drops: "overflow_drops",
    expiry_drops: "expiry_drops",
    cancelled_packets: "cancelled_packets",
    recovery_drops: "recovery_drops",
    discontinuities: "discontinuities",
    callback_active: "callback_active",
    callback_age_ms: "callback_age_ms",
    max_callback_ms: "max_callback_ms",
});

wire_struct!(VideoStreamLayerDiagnostics {
    dispatch: "dispatch"(omit),
    rid: "rid",
    ssrc: "ssrc",
    started_at: "started_at",
    ingress: "ingress",
    h264_rejects: "h264_rejects"(omit),
    keyframe_requests: "keyframe_requests"(omit),
});

wire_struct!(VideoStreamForwardDiagnostics {
    source_ssrc: "source_ssrc",
    rid: "rid",
    output_ssrc: "output_ssrc",
    stage: "stage",
});

wire_struct!(VideoStreamDiagnostics {
    publisher_id: "publisher_id",
    slot: "slot",
    generation: "generation"(str_u64),
    session: "session"(str_u64),
    sampled_at: "sampled_at",
    sender_report: "sender_report",
    layers: "layers"(array),
    forwarding: "forwarding",
});

wire_struct!(VideoStreamControl {
    encrypted_codecs: "encrypted_codecs"(omit),
    action: "action",
    publisher_id: "publisher_id",
    slot: "slot",
    generation: "generation"(str_u64),
    revision: "revision"(str_u64),
    session: "session"(str_u64),
    active: "active",
    jpeg: "jpeg"(bytes_omit),
    quality_mode: "quality_mode"(omit),
    codecs: "codecs"(omit),
    hevc_level_id: "hevc_level_id"(omit),
    codec_revision: "codec_revision"(str_u64_omit),
});

wire_struct!(VideoStream {
    watch_revision: "watch_revision"(str_u64),
    viewer_count: "viewer_count"(omit),
    viewers: "viewers"(omit),
    publisher_id: "publisher_id",
    slot: "slot",
    generation: "generation"(str_u64),
    preview_at: "preview_at",
    quality_mode: "quality_mode"(omit),
    codec: "codec"(omit),
    hevc_level_id: "hevc_level_id"(omit),
    codec_revision: "codec_revision"(str_u64_omit),
    upload_active: "upload_active"(omit),
});

wire_struct!(VideoStreamResult {
    action: "action",
    publisher_id: "publisher_id",
    slot: "slot",
    generation: "generation"(str_u64),
    revision: "revision"(str_u64),
    session: "session"(str_u64),
    active: "active",
    streams: "streams"(array),
    jpeg: "jpeg"(bytes_omit),
    preview_at: "preview_at",
    diagnostics: "diagnostics"(omit),
    quality_mode: "quality_mode"(omit),
    codec: "codec"(omit),
    hevc_level_id: "hevc_level_id"(omit),
    codec_revision: "codec_revision"(str_u64_omit),
    upload_active: "upload_active"(omit),
});

wire_struct!(VideoRtxRepairDiagnostics {
    first_repairs: "first_repairs",
    repeat_repairs: "repeat_repairs",
    repeat_gap_histogram: "repeat_gap_histogram",
    max_repeat_gap_us: "max_repeat_gap_us",
});

wire_struct!(VideoUpstreamTwccDispatchDiagnostics {
    closed: "closed",
    accepted: "accepted",
    written: "written",
    write_errors: "write_errors",
    dropped_overflow: "dropped_overflow",
    dropped_expired: "dropped_expired",
    dropped_closed: "dropped_closed",
    rejected_oversize: "rejected_oversize",
    rejected_invalid: "rejected_invalid",
    queued_batches: "queued_batches",
    queued_bytes: "queued_bytes",
    oldest_age_ms: "oldest_age_ms",
});

wire_struct!(VideoUpstreamFeedbackDiagnostics {
    started_at: "started_at",
    sample_ms: "sample_ms",
    closed: "closed",
    attempts: "attempts",
    completed_writes: "completed_writes",
    reports: "reports",
    reported_packets: "reported_packets",
    write_errors: "write_errors",
    duration_total_us: "duration_total_us",
    duration_max_us: "duration_max_us",
    duration_histogram: "duration_histogram",
    last_attempt_age_us: "last_attempt_age_us",
    last_attempt_gap_us: "last_attempt_gap_us",
    max_attempt_gap_us: "max_attempt_gap_us",
    in_flight: "in_flight",
    in_flight_oldest_age_us: "in_flight_oldest_age_us",
    in_flight_age_unknown: "in_flight_age_unknown",
    in_flight_overflow: "in_flight_overflow",
    dispatch: "dispatch"(omit),
});

wire_struct!(VideoUpstreamReadTimingDiagnostics {
    started_at: "started_at",
    sample_ms: "sample_ms",
    closed: "closed",
    sample_every: "sample_every",
    read_calls: "read_calls",
    sampled_calls: "sampled_calls",
    completed_samples: "completed_samples",
    read_errors: "read_errors",
    missing_inner: "missing_inner",
    invalid_token: "invalid_token",
    duration_total_us: "duration_total_us",
    duration_max_us: "duration_max_us",
    duration_histogram: "duration_histogram",
});

wire_struct!(VideoTerminalDropReasons {
    unclassified: "unclassified",
    missing_binding: "missing_binding",
    invalid_ticket: "invalid_ticket",
    missing_ticket: "missing_ticket",
    inactive_stream: "inactive_stream",
    expired_ticket: "expired_ticket",
    policy_busy: "policy_busy",
    policy_revision: "policy_revision",
    scope_declined: "scope_declined",
    guard_declined: "guard_declined",
});

wire_struct!(VideoTerminalDropDiagnostics {
    primary: "primary",
    rtx: "rtx",
    padding: "padding",
});

wire_struct!(VideoPacerDiagnostics {
    target_bitrate_bps: "target_bitrate_bps",
    queued_packets: "queued_packets",
    queued_bytes: "queued_bytes",
    oldest_age_ms: "oldest_age_ms",
    dropped_queue_full: "dropped_queue_full",
    dropped_expired: "dropped_expired",
    dropped_retired: "dropped_retired",
    dropped_scope: "dropped_scope",
    terminal_drops: "terminal_drops"(omit),
    coalesced_repairs: "coalesced_repairs"(omit),
    sent_packets: "sent_packets",
    sent_bytes: "sent_bytes",
    final_write_failures: "final_write_failures",
    feedback_reports: "feedback_reports",
    feedback_age_ms: "feedback_age_ms",
});

wire_struct!(VideoOperatorViewer {
    client_id: "client_id",
    nickname: "nickname",
    client_version: "client_version",
    connection_state: "connection_state",
    session: "session"(str_u64),
    watch_revision: "watch_revision"(str_u64),
    watch_epoch: "watch_epoch"(str_u64),
    watching: "watching",
    output_exists: "output_exists",
    output_active: "output_active",
    output_ssrc: "output_ssrc",
    forwarding: "forwarding",
    pacer: "pacer",
    rtx_repairs: "rtx_repairs"(omit),
});

wire_struct!(VideoOperatorPublication {
    upstream_feedback: "upstream_feedback"(omit),
    upstream_read_timing: "upstream_read_timing"(omit),
    publisher_id: "publisher_id",
    publisher_nickname: "publisher_nickname",
    publisher_version: "publisher_version",
    slot: "slot",
    generation: "generation"(str_u64),
    channel_id: "channel_id",
    layers: "layers"(array),
    sender_report: "sender_report",
    viewers: "viewers"(array),
    viewers_truncated: "viewers_truncated",
});

wire_struct!(VideoOperatorDiagnostics {
    sampled_at: "sampled_at",
    publications: "publications"(array),
    truncated: "truncated",
});

wire_struct!(VoiceClientReport {
    received_at: "received_at",
    age_ms: "age_ms",
    stale: "stale",
    report: "report",
});

wire_struct!(VoiceServerTrack {
    ssrc: "ssrc",
    publisher_id: "publisher_id",
    slot: "slot",
    received_at: "received_at",
    age_ms: "age_ms",
    stale: "stale",
    packets_lost: "packets_lost",
    fraction_lost: "fraction_lost",
    jitter_ms: "jitter_ms",
});

wire_struct!(VoiceIngressDiagnostics {
    publication: "publication",
    ssrc: "ssrc",
    started_at: "started_at",
    age_ms: "age_ms",
    stale: "stale",
    packets: "packets",
    bytes: "bytes",
    sample_ms: "sample_ms",
    packets_per_second: "packets_per_second",
    jitter_ms: "jitter_ms",
    max_gap_ms: "max_gap_ms",
    burst_packets: "burst_packets",
});

wire_struct!(VoiceMediaPath {
    publisher_id: "publisher_id",
    slot: "slot",
    output_ssrc: "output_ssrc",
    ingress: "ingress",
});

wire_struct!(VoiceTransportDiagnostics {
    connection_state: "connection_state",
    receiver_reports: "receiver_reports"(array),
    paths: "paths"(omit),
});

wire_struct!(VoiceHistoryPoint {
    observed_at: "observed_at",
    track_count: "track_count",
    loss_percent: "loss_percent",
    discard_percent: "discard_percent",
    concealment_percent: "concealment_percent",
    buffer_ms: "buffer_ms",
    rtt_ms: "rtt_ms",
    output_state: "output_state",
});

wire_struct!(VoiceCorrelatedPath {
    publisher_id: "publisher_id",
    slot: "slot",
    output_ssrc: "output_ssrc",
    ingress: "ingress",
    sender: "sender",
    sender_age_ms: "sender_age_ms",
    receiver: "receiver",
    feedback: "feedback",
});

wire_struct!(VoiceDiagnostics {
    client_version: "client_version",
    server_version: "server_version",
    observed_at: "observed_at",
    client_id: "client_id",
    nickname: "nickname",
    channel_id: "channel_id",
    ping_ms: "ping_ms",
    client_report: "client_report",
    transport: "transport",
    history: "history"(omit),
    paths: "paths"(omit),
});
