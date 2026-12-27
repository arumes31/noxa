//! Voice telemetry and video stream diagnostics validation
//! (port of `internal/netproto/voice_diagnostics.go` and `stream_diagnostics.go`).

use std::collections::HashSet;

pub const CAPABILITY_STREAM_DIAGNOSTICS: &str = "stream_diagnostics_v1";
pub const CAPABILITY_VOICE_TELEMETRY: &str = "voice-telemetry-v1";
pub const MAX_VOICE_DIAGNOSTIC_TRACKS: usize = 64;
pub const MAX_VOICE_TELEMETRY_BYTES: usize = 32 * 1024;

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
