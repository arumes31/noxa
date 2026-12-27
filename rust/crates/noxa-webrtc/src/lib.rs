//! Core deterministic and stateful WebRTC RTP media pipeline (Part 1 of
//! `internal/webrtc`).
//!
//! Covers:
//! - RTP/RTCP wire-compatible headers, sequence-delta arithmetic, codec
//!   admission (`VP8`, `H.264`, `H.265`, `RTX`), VP8/H.264 bounds inspection,
//!   and VP8/H.264/H.265/audio continuity translation ([`rtp`], [`codec`]).
//! - H.264 and H.265 RTP access-unit forwarding, parameter-set/keyframe
//!   detection, and discontinuity diagnostics ([`h264_forward`], [`h265_forward`]).
//! - Bounded video RTP reorder buffer with adaptive RTT repair deadlines
//!   ([`video_reorder`]).
//! - Per-source GOP cache, refill tracking, and backfill queueing
//!   ([`video_gop_cache`]).
//! - Capture-time NTP/SR timing preservation, egress timing generations, and
//!   server-clock fallback ([`media_timing`]).
//! - Operator upstream timing & read-stage diagnostics
//!   ([`upstream_timing_diagnostic`]).
//! - Media egress ticket authorization, terminal drop counters, backoff, and
//!   video stage/RTX repair diagnostics ([`media_egress`]).
//! - Media pacer with voice priority, overload throttling, repair coalescing,
//!   and RTX sequence management ([`media_pacer`]).
//! - Video publication, watch consent, quality/codec selection, and startup
//!   sequencing state machine ([`video_watch`]).
//!
//! Live `rtc` `PeerConnection`, `Engine`, `Router` fanout, and `Voice` peer
//! wiring are deferred to Wave 3E-2.

pub mod codec;
pub mod h264_forward;
pub mod h265_forward;
pub mod media_egress;
pub mod media_pacer;
pub mod media_timing;
pub mod rtp;
pub mod upstream_timing_diagnostic;
pub mod video_gop_cache;
pub mod video_reorder;
pub mod video_watch;

pub use codec::{
    AudioContinuity, H264AccessUnit, H264BoundsError, H264BoundsInspector, H264Picture, H264Pps,
    H264Slice, H264Sps, VIDEO_CODEC_H264, VIDEO_CODEC_H265, VIDEO_CODEC_VP8, VideoBounds,
    VideoContinuity, Vp8BoundsInspector, admitted_h264_codec, admitted_h265_level,
    admitted_video_formats, parse_h264_pps, parse_h264_slice, parse_h264_sps, preflight_h264_sps,
    repair_format_payload, same_video_codec, single_format_parameter, valid_h264_temporal_prefix,
    valid_hevc_level, video_codec_capabilities, video_format_capabilities,
};
pub use h264_forward::{
    H264_ACCESS_UNIT_BYTES, H264_ACCESS_UNIT_NALS, H264_ACCESS_UNIT_PACKETS, H264_ACCESS_UNIT_WAIT,
    H264_DISCONTINUITY_SEQUENCE, H264_DISCONTINUITY_SSRC, H264_DISCONTINUITY_TIMESTAMP,
    H264_FORWARD_IDLE_WAIT, H264_FORWARD_MAX_WAIT, H264_PARAMETER_BYTES, H264DiscontinuityMask,
    H264ForwardFrame, H264ForwardResult, H264RejectReason,
};
pub use h265_forward::{H265ForwardFrame, H265ForwardResult, h265_header, h265_unit_vcl_type};
pub use media_egress::{
    EgressScopeMode, EgressWriteResult, MEDIA_AUDIO_TICKET_COUNT, MEDIA_EGRESS_RETRY_MAX,
    MEDIA_TICKET_COUNT, MEDIA_TICKET_LIFETIME, MEDIA_VIDEO_TICKET_LIFETIME, MediaDelivery,
    MediaEgressRegistry, MediaEgressStream, MediaGuardFn, MediaPacketKind,
    MediaTerminalDropCounters, MediaTerminalDropReason, MediaTicket, PolicyCheckFn,
    PolicyCheckOutcome, ScopeCheckFn, VideoH264RejectDiagnostics, VideoPacerDiagnostics,
    VideoRepairTicketDiagnostic, VideoRtxRepairDiagnostics, VideoStageCounter, VideoStageSnapshot,
    VideoTerminalDropDiagnostics, VideoTerminalDropReasons, WriteErrorKind,
};
pub use media_pacer::{
    MEDIA_AUDIO_BUSY_RETRY, MEDIA_AUDIO_BYTES, MEDIA_AUDIO_LIFETIME, MEDIA_AUDIO_PACKETS,
    MEDIA_INITIAL_BITRATE, MEDIA_INPUT_BIN, MEDIA_INPUT_BINS, MEDIA_OVERLOAD_RATIO,
    MEDIA_PACER_BYTES, MEDIA_PACER_INITIAL_PACKETS, MEDIA_PACER_LIFETIME, MEDIA_PACER_PACKETS,
    MEDIA_PACER_SUSTAINED_BURST, MEDIA_PACING_GAIN, MEDIA_RTX_SEQUENCE_STATES, MediaPacer,
    MediaRepairKey, PacedStreamConfig, PacerError, RtpWriterFn, queued_repair_key,
};
pub use media_timing::{
    EgressTiming, EgressTimingSnapshot, LocalSendStats, NTP_EPOCH_OFFSET, SENDER_REPORT_IDLE,
    SENDER_REPORT_INTERVAL, SENT_REPORT_HISTORY, SOURCE_TIMING_MAX_AGE, SourceTimingMapping,
    SourceTimingTable, TIMING_GENERATION_HOLDOFF, TIMING_PRESERVE_MAX_STEP,
    TIMING_PRESERVE_TOLERANCE, ntp_add, ntp_duration, rtp_duration, rtp_ticks, server_clock_report,
    server_ntp,
};
pub use noxa_gocompat_time::Time;
pub use rtp::{
    EXTENSION_PROFILE_ONE_BYTE, EXTENSION_PROFILE_TWO_BYTE, KEYFRAME_REQUEST_WINDOW,
    MEDIA_SOCKET_WRITE_TIMEOUT, MICROSECOND, MILLISECOND, MIME_TYPE_H264, MIME_TYPE_H265,
    MIME_TYPE_OPUS, MIME_TYPE_RTX, MIME_TYPE_VP8, MINUTE, ReceptionReport, RtcpFeedback,
    RtpCodecCapability, RtpCodecParameters, RtpError, RtpHeader, RtpPacket, SECOND, SLOT_CAM,
    SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, SenderReport, TIMING_TRANSPORT_URI, Vp8Descriptor,
    h264_emulation_prevention_remove, is_video_padding, now_time, parse_vp8_descriptor,
    rtp_sequence_delta,
};
pub use upstream_timing_diagnostic::{
    StreamRouteRequest, StreamTimingDiagnostics, StreamTimingFeedback, StreamTimingReadStage,
    StreamTimingReadStages, StreamTimingRequest, StreamTimingRtp, StreamTimingStageTotals,
    TwccChunk, TwccFeedback, TwccRecvDelta, UPSTREAM_READ_STAGE_BUDGET, UPSTREAM_READ_STAGE_ROWS,
    UPSTREAM_READ_STAGE_THRESHOLD, UPSTREAM_TIMING_DURATION, UPSTREAM_TIMING_MAX_BYTES,
    UPSTREAM_TIMING_MAX_REPORTS, UPSTREAM_TIMING_MAX_RTP, UPSTREAM_TIMING_RETENTION,
    UpstreamTimingSession, copy_timing_feedback, timing_extension_id,
};
pub use video_gop_cache::{
    GOP_BACKFILL_MAX, GOP_CACHE_LIVENESS, GOP_CACHE_MAX_AGE, GOP_CACHE_MAX_BYTES,
    GOP_CACHE_MAX_DRAIN, GOP_CACHE_MAX_PACKETS, GOP_REFILL_INTERVAL, GOP_REFILL_TIMEOUT,
    GopBackfillPacket, GopBackfillQueue, GopCache, GopInjectOutcome, GopRefillTracker, GopUnit,
    gop_cacheable, inject_gop,
};
pub use video_reorder::{
    OrderedVideoPacket, VIDEO_REORDER_BYTES, VIDEO_REORDER_MIN_WAIT, VIDEO_REORDER_PACKETS,
    VIDEO_REORDER_WAIT, VIDEO_REPAIR_POLL, VIDEO_REPAIR_RTT_FRESHNESS,
    VIDEO_REPAIR_RTT_QUERY_INTERVAL, VideoReorder, adaptive_video_repair_wait,
};
pub use video_watch::{
    PublisherAccess, StartupFlushResult, StartupKeyframeRequest, StartupOutputState,
    VideoPublication, VideoWatchError, VideoWatchManager, WATCH_STARTUP_TRIES, WatchKey,
    layer_fallback, quality_to_rid, watch_slot,
};
