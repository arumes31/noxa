//! Live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`) WebRTC peer connection
//! wrapper, local/remote RTP track adapters, SDP budget & bounds enforcement,
//! and sans-IO UDP event pump (`peer.go`, `peer_video_bounds.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use noxa_mediacc_gcc::{NoOpPacer, SendSideBwe, SendSideBweConfig};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Attribute, Interceptor, Packet, Registry, Slot, StreamInfo, TaggedPacket};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::certificate::RTCCertificate;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_nack, configure_rtcp_reports, configure_twcc_receiver_only,
};
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_AV1, MIME_TYPE_H264 as RTC_MIME_H264, MIME_TYPE_OPUS as RTC_MIME_OPUS,
    MIME_TYPE_RTX as RTC_MIME_RTX, MIME_TYPE_VP8 as RTC_MIME_VP8, MIME_TYPE_VP9, MediaEngine,
};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::{RTCPeerConnectionState, RTCSignalingState};
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit, RTCIceServer,
};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::receiver_report::ReceiverReport as RtcReceiverReport;
use rtc::rtcp::sender_report::SenderReport as RtcSenderReport;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RTCRtpHeaderExtensionCapability, RtpCodecKind,
};
use rtc::rtp_transceiver::{
    RTCRtpReceiverId, RTCRtpSenderId, RTCRtpTransceiverDirection, RTCRtpTransceiverId,
};
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::statistics::StatsSelector;
use rtc::statistics::report::RTCStatsReportEntry;
use rtc::statistics::stats::ice_candidate_pair::RTCStatsIceCandidatePairState;
use tracing::{debug, info, warn};

use crate::codec::{VideoBounds, admitted_video_formats};
use crate::media_delivery::{MediaWriteError, TrackWriter};
use crate::media_egress::MediaEgressRegistry;
use crate::media_socket::{MEDIA_OPUS_PAYLOAD_TYPE, MediaUdpSocket};
use crate::peer_video_repair_rtt::{
    IceCandidatePairSample, VideoRepairRttHandle, VideoRepairRttTracker,
    video_repair_rtt_from_stats,
};
use crate::remote_ice_policy::RemoteIcePolicy;
use crate::rtp::{
    MIME_TYPE_H265, ReceptionReport, RtpCodecCapability, RtpCodecParameters, RtpHeader, RtpPacket,
    SECOND, now_time,
};
use crate::sdp_helpers::{
    MAX_REMOTE_ICE_CANDIDATES, MAX_REMOTE_RIDS, PeerError, candidate_ip, check_remote_sdp_budget,
    description_candidates, extract_sdp_ufrag, inspect_offered_video_sections, offer_restarts_ice,
    stabilize_offer_extensions,
};

/// RFC 6464 client-to-mixer audio level RTP header extension URI.
pub const AUDIO_LEVEL_URI: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
/// RFC 8843 MID RTP header extension URI.
pub const MID_EXT_URI: &str = "urn:ietf:params:rtp-hdrext:sdes:mid";

/// Codec policy governing what the SFU negotiates (`engine.go:MediaPolicy`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MediaPolicy {
    pub e2ee: bool,
}

/// Signaling state mirrored from `rtc::RTCSignalingState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalingState {
    Stable,
    HaveLocalOffer,
    HaveRemoteOffer,
    HaveLocalPranswer,
    HaveRemotePranswer,
    Closed,
}

impl From<RTCSignalingState> for SignalingState {
    fn from(s: RTCSignalingState) -> Self {
        match s {
            RTCSignalingState::Stable => Self::Stable,
            RTCSignalingState::HaveLocalOffer => Self::HaveLocalOffer,
            RTCSignalingState::HaveRemoteOffer => Self::HaveRemoteOffer,
            RTCSignalingState::HaveLocalPranswer => Self::HaveLocalPranswer,
            RTCSignalingState::HaveRemotePranswer => Self::HaveRemotePranswer,
            RTCSignalingState::Closed | RTCSignalingState::Unspecified => Self::Closed,
            _ => Self::Closed,
        }
    }
}

/// Overall peer connection state mirrored from `rtc::RTCPeerConnectionState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
    Closed,
}

impl From<RTCPeerConnectionState> for ConnectionState {
    fn from(s: RTCPeerConnectionState) -> Self {
        match s {
            RTCPeerConnectionState::New => Self::New,
            RTCPeerConnectionState::Connecting => Self::Connecting,
            RTCPeerConnectionState::Connected => Self::Connected,
            RTCPeerConnectionState::Disconnected => Self::Disconnected,
            RTCPeerConnectionState::Failed => Self::Failed,
            RTCPeerConnectionState::Closed | RTCPeerConnectionState::Unspecified => Self::Closed,
            _ => Self::Closed,
        }
    }
}

/// Trickled ICE candidate exchanged over signaling.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalIceCandidate {
    pub candidate: String,
    pub sdp_mid: String,
    pub sdp_mline_index: u16,
}

/// Per-outbound-track RTCP Receiver Report measurement (`peer.go:ReceiverReportStats`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReceiverReportStats {
    pub ssrc: u32,
    pub kind: String,
    pub packets_lost: i32,
    pub fraction_lost: f64,
    pub jitter_ns: i64,
    pub rtt_ns: i64,
}

/// Inbound RTCP event surfaced by [`PeerConnectionWrapper`].
#[derive(Debug, Clone)]
pub enum InboundRtcp {
    Pli { media_ssrc: u32 },
    Fir { media_ssrcs: Vec<u32> },
    ReceiverReports(Vec<ReceptionReport>),
}

/// Marks inbound RTCP with `Attribute::DeliverToApplication` so viewer PLI/FIR
/// and receiver reports reach `poll_read()` instead of being swallowed by
/// default interceptors.
#[derive(Default)]
struct DeliverRtcp {
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for DeliverRtcp {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), RtcError> {
        if matches!(msg.message.packet, Packet::Rtcp(_)) {
            msg.message.add(Attribute::DeliverToApplication);
        }
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        self.write.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write.pop_front()
    }

    fn handle_timeout(&mut self, _now: Instant) -> Result<(), RtcError> {
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        None
    }
}

impl Interceptor for DeliverRtcp {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// Registers the SFU's audio/video codecs according to `enable_av1`, `bounds`,
/// and `policy` (`engine.go:registerCodecsWithPolicy`).
pub fn register_media_engine_codecs(
    media: &mut MediaEngine,
    enable_av1: bool,
    bounds: VideoBounds,
    policy: MediaPolicy,
) -> Result<(), PeerError> {
    let make_codec = |mime: &str, clock_rate: u32, channels: u16, fmtp: &str, payload_type: u8| {
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: mime.to_owned(),
                clock_rate,
                channels,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type,
        }
    };

    media
        .register_codec(
            make_codec(
                RTC_MIME_OPUS,
                48_000,
                2,
                "minptime=10;useinbandfec=1",
                MEDIA_OPUS_PAYLOAD_TYPE,
            ),
            RtpCodecKind::Audio,
        )
        .map_err(|e| PeerError::Other(format!("opus: {e}")))?;

    media
        .register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: AUDIO_LEVEL_URI.to_owned(),
            },
            RtpCodecKind::Audio,
            None,
        )
        .map_err(|e| PeerError::Other(format!("audio-level header extension: {e}")))?;

    let mut register_video = |codec: RTCRtpCodecParameters| -> Result<(), PeerError> {
        let pt = codec.payload_type;
        media
            .register_codec(codec, RtpCodecKind::Video)
            .map_err(|e| PeerError::Other(e.to_string()))?;
        media
            .register_codec(
                make_codec(RTC_MIME_RTX, 90_000, 0, &format!("apt={pt}"), pt + 1),
                RtpCodecKind::Video,
            )
            .map_err(|e| PeerError::Other(e.to_string()))
    };

    let vp8_fmtp = if bounds != VideoBounds::default() {
        let macroblocks = ((bounds.width + 15) / 16) * ((bounds.height + 15) / 16);
        format!("max-fs={macroblocks}")
    } else {
        String::new()
    };
    register_video(make_codec(RTC_MIME_VP8, 90_000, 0, &vp8_fmtp, 96))
        .map_err(|e| PeerError::Other(format!("vp8: {e}")))?;

    if bounds != VideoBounds::default() && !policy.e2ee {
        return Ok(());
    }

    if !policy.e2ee {
        register_video(make_codec(MIME_TYPE_VP9, 90_000, 0, "", 98))
            .map_err(|e| PeerError::Other(format!("vp9: {e}")))?;
    }

    register_video(make_codec(
        RTC_MIME_H264,
        90_000,
        0,
        "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
        102,
    ))
    .map_err(|e| PeerError::Other(format!("h264: {e}")))?;

    if policy.e2ee {
        return Ok(());
    }

    register_video(make_codec(
        MIME_TYPE_H265,
        90_000,
        0,
        "profile-id=1;tier-flag=0;level-id=186;tx-mode=SRST",
        116,
    ))
    .map_err(|e| PeerError::Other(format!("h265: {e}")))?;

    if enable_av1 {
        register_video(make_codec(MIME_TYPE_AV1, 90_000, 0, "", 45))
            .map_err(|e| PeerError::Other(format!("av1: {e}")))?;
    }

    Ok(())
}

/// Builds a fresh `rtc` [`RTCPeerConnection`] using the provided certificate,
/// ICE servers, codec policy, and `aws-lc-rs` crypto provider.
pub(crate) fn build_rtc_peer_connection(
    certificate: RTCCertificate,
    ice_servers: Vec<RTCIceServer>,
    enable_av1: bool,
    bounds: VideoBounds,
    policy: MediaPolicy,
) -> Result<RTCPeerConnection, PeerError> {
    let mut media = MediaEngine::default();
    register_media_engine_codecs(&mut media, enable_av1, bounds, policy)?;

    let registry = Registry::new().with(Slot::from(14_000), DeliverRtcp::default());
    let registry = configure_nack(registry, &mut media);
    media
        .register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: MID_EXT_URI.to_owned(),
            },
            RtpCodecKind::Video,
            None,
        )
        .map_err(|e| PeerError::Other(format!("mid header extension: {e}")))?;
    let registry = configure_twcc_receiver_only(registry, &mut media)
        .map_err(|e| PeerError::Other(format!("twcc interceptor: {e}")))?;
    let registry = configure_rtcp_reports(registry);

    let mut cfg = RTCConfigurationBuilder::new().with_certificates(vec![certificate]);
    if !ice_servers.is_empty() {
        cfg = cfg.with_ice_servers(ice_servers);
    }

    RTCPeerConnectionBuilder::new()
        .with_configuration(cfg.build())
        .with_setting_engine(
            SettingEngineBuilder::new()
                .with_multicast_dns_mode(MulticastDnsMode::Disabled)
                .build(),
        )
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .build(Instant::now())
        .map_err(|e| PeerError::Other(format!("building peer connection: {e}")))
}

/// Builds a host candidate SDP attribute string for `(address, port)`.
pub fn format_host_candidate(address: &str, port: u16) -> Result<String, PeerError> {
    let host = CandidateHostConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: address.to_owned(),
            port,
            component: 1,
            ..Default::default()
        },
        ..Default::default()
    }
    .new_candidate_host()
    .map_err(|e| PeerError::Other(format!("building host candidate: {e}")))?;
    let json = RTCIceCandidate::from(&host)
        .to_json()
        .map_err(|e| PeerError::Other(format!("serializing host candidate: {e}")))?;
    Ok(json.candidate)
}

/// Converts an `rtc::rtp::Packet` into the crate's [`RtpPacket`].
pub fn from_rtc_rtp(pkt: &rtc::rtp::Packet) -> RtpPacket {
    let mut extensions = Vec::with_capacity(pkt.header.extensions.len());
    for ext in &pkt.header.extensions {
        extensions.push((ext.id, ext.payload.to_vec()));
    }
    RtpPacket {
        header: RtpHeader {
            version: pkt.header.version,
            padding: pkt.header.padding,
            extension: pkt.header.extension,
            marker: pkt.header.marker,
            payload_type: pkt.header.payload_type,
            sequence_number: pkt.header.sequence_number,
            timestamp: pkt.header.timestamp,
            ssrc: pkt.header.ssrc,
            csrc: pkt.header.csrc.clone(),
            extension_profile: pkt.header.extension_profile,
            extensions,
            padding_size: 0,
        },
        payload: pkt.payload.to_vec(),
        padding_size: 0,
    }
}

/// Converts a crate [`RtpPacket`] into an `rtc::rtp::Packet`, clearing header
/// extensions so publisher-side extension IDs never leak to subscribers.
pub fn to_rtc_rtp_stripped(pkt: &RtpPacket, payload_type: u8, ssrc: u32) -> rtc::rtp::Packet {
    rtc::rtp::Packet {
        header: rtc::rtp::header::Header {
            version: 2,
            padding: pkt.header.padding,
            extension: false,
            marker: pkt.header.marker,
            payload_type,
            sequence_number: pkt.header.sequence_number,
            timestamp: pkt.header.timestamp,
            ssrc,
            csrc: pkt.header.csrc.clone(),
            extension_profile: 0,
            extensions: Vec::new(),
            extensions_padding: 0,
        },
        payload: Bytes::copy_from_slice(&pkt.payload),
    }
}

/// Converts a crate [`RtpPacket`] into an `rtc::rtp::Packet`, preserving header
/// extensions (used by client senders in loopback tests).
pub fn to_rtc_rtp_with_extensions(
    pkt: &RtpPacket,
    payload_type: u8,
    ssrc: u32,
) -> rtc::rtp::Packet {
    let extensions: Vec<rtc::rtp::header::Extension> = pkt
        .header
        .extensions
        .iter()
        .map(|(id, payload)| rtc::rtp::header::Extension {
            id: *id,
            payload: Bytes::copy_from_slice(payload),
        })
        .collect();
    rtc::rtp::Packet {
        header: rtc::rtp::header::Header {
            version: 2,
            padding: pkt.header.padding,
            extension: !extensions.is_empty(),
            marker: pkt.header.marker,
            payload_type,
            sequence_number: pkt.header.sequence_number,
            timestamp: pkt.header.timestamp,
            ssrc,
            csrc: pkt.header.csrc.clone(),
            extension_profile: if extensions.is_empty() {
                0
            } else if pkt.header.extension_profile != 0 {
                pkt.header.extension_profile
            } else {
                crate::rtp::EXTENSION_PROFILE_ONE_BYTE
            },
            extensions,
            extensions_padding: 0,
        },
        payload: Bytes::copy_from_slice(&pkt.payload),
    }
}

// ---------------------------------------------------------------------------
// Inbound RemoteTrack & Outbound LocalTrack
// ---------------------------------------------------------------------------

const REMOTE_TRACK_QUEUE_CAP: usize = 2048;

struct RemoteTrackQueue {
    packets: VecDeque<(RtpPacket, RtpCodecParameters)>,
    closed: bool,
    current_codec: RtpCodecParameters,
}

/// Inbound media track delivered by [`PeerConnectionWrapper`] `on_track`.
///
/// Implements the synchronous read model used by `Router`'s audio and video
/// read loops (`ReadLoop`, `ReadVideoLoop`).
pub struct RemoteTrack {
    track_id: String,
    stream_ids: Vec<String>,
    is_video: bool,
    rid: String,
    ssrc: AtomicU32,
    audio_level_ext_id: u8,
    queue: Arc<(Mutex<RemoteTrackQueue>, Condvar)>,
}

impl RemoteTrack {
    fn new(
        track_id: String,
        stream_ids: Vec<String>,
        is_video: bool,
        rid: String,
        ssrc: u32,
        audio_level_ext_id: u8,
        initial_codec: RtpCodecParameters,
    ) -> Self {
        Self {
            track_id,
            stream_ids,
            is_video,
            rid,
            ssrc: AtomicU32::new(ssrc),
            audio_level_ext_id,
            queue: Arc::new((
                Mutex::new(RemoteTrackQueue {
                    packets: VecDeque::new(),
                    closed: false,
                    current_codec: initial_codec,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn id(&self) -> &str {
        &self.track_id
    }

    pub fn stream_ids(&self) -> &[String] {
        &self.stream_ids
    }

    pub fn is_video(&self) -> bool {
        self.is_video
    }

    pub fn rid(&self) -> &str {
        &self.rid
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc.load(Ordering::Relaxed)
    }

    pub fn audio_level_ext_id(&self) -> u8 {
        self.audio_level_ext_id
    }

    pub fn codec(&self) -> RtpCodecParameters {
        self.queue
            .0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_codec
            .clone()
    }

    pub(crate) fn push(&self, pkt: RtpPacket, codec: Option<RtpCodecParameters>) {
        self.ssrc.store(pkt.header.ssrc, Ordering::Relaxed);
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        if q.closed {
            return;
        }
        if let Some(c) = codec {
            q.current_codec = c;
        }
        if q.packets.len() >= REMOTE_TRACK_QUEUE_CAP {
            q.packets.pop_front();
        }
        let codec_snap = q.current_codec.clone();
        q.packets.push_back((pkt, codec_snap));
        self.queue.1.notify_one();
    }

    pub(crate) fn close(&self) {
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        q.closed = true;
        self.queue.1.notify_all();
    }

    /// Blocks until the next RTP packet arrives or the track closes.
    pub fn read_rtp(&self) -> Option<RtpPacket> {
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((pkt, _)) = q.packets.pop_front() {
                return Some(pkt);
            }
            if q.closed {
                return None;
            }
            q = self.queue.1.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Waits up to `timeout` for the next RTP packet. Returns `Ok(Some(pkt))`,
    /// `Ok(None)` on timeout, or `Err(PeerError)` when closed.
    pub fn read_rtp_timeout(&self, timeout: Duration) -> Result<Option<RtpPacket>, PeerError> {
        let deadline = Instant::now() + timeout;
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some((pkt, _)) = q.packets.pop_front() {
                return Ok(Some(pkt));
            }
            if q.closed {
                return Err(PeerError::Other("track closed".to_owned()));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            let (next, _) = self
                .queue
                .1
                .wait_timeout(q, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
        }
    }
}

/// Outbound media track backed by an `rtc` [`RTCRtpSenderId`].
///
/// Implements [`TrackWriter`] for zero-copy SFU fanout and direct loopback sending.
pub struct LocalTrack {
    inner: Arc<PeerInner>,
    sender_id: RTCRtpSenderId,
    ssrc: u32,
    track_id: String,
    stream_id: String,
    codec: RtpCodecCapability,
    strip_extensions: bool,
    closed: AtomicBool,
}

impl LocalTrack {
    pub fn sender_id(&self) -> RTCRtpSenderId {
        self.sender_id
    }

    pub fn ssrc(&self) -> u32 {
        self.ssrc
    }

    pub fn track_id(&self) -> &str {
        &self.track_id
    }

    pub fn stream_id(&self) -> &str {
        &self.stream_id
    }

    pub fn codec(&self) -> &RtpCodecCapability {
        &self.codec
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Writes `pkt` through the underlying `rtc` sender and flushes SRTP
    /// datagrams to the UDP socket immediately.
    pub fn write_rtp_packet(&self, pkt: &RtpPacket) -> Result<(), PeerError> {
        if self.closed.load(Ordering::Acquire) || self.inner.closed.load(Ordering::Acquire) {
            return Err(PeerError::Other("track closed".to_owned()));
        }
        let now = Instant::now();
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let leg_pt = st.resolve_sender_pt(self.sender_id, &self.codec.mime_type);
            let pt = leg_pt.unwrap_or(if pkt.header.payload_type != 0 {
                pkt.header.payload_type
            } else if self.codec.mime_type.eq_ignore_ascii_case(RTC_MIME_OPUS) {
                MEDIA_OPUS_PAYLOAD_TYPE
            } else {
                96
            });
            let rtc_pkt = if self.strip_extensions {
                to_rtc_rtp_stripped(pkt, pt, self.ssrc)
            } else {
                to_rtc_rtp_with_extensions(pkt, pt, self.ssrc)
            };
            if let Some(mut sender) = st.pc.rtp_sender(self.sender_id) {
                sender
                    .write_rtp(now, rtc_pkt)
                    .map_err(|e| PeerError::Other(format!("write_rtp: {e}")))?;
            } else {
                return Err(PeerError::Other("sender removed".to_owned()));
            }
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound);
        Ok(())
    }
}

impl TrackWriter for LocalTrack {
    fn write_rtp(&self, pkt: &RtpPacket) -> Result<(), MediaWriteError> {
        self.write_rtp_packet(pkt)
            .map_err(|e| Box::new(e) as MediaWriteError)
    }
}

// ---------------------------------------------------------------------------
// PeerConnectionWrapper
// ---------------------------------------------------------------------------

pub type OnTrackFn = Arc<dyn Fn(Arc<RemoteTrack>) + Send + Sync>;
pub type OnRtcpFn = Arc<dyn Fn(InboundRtcp) + Send + Sync>;
pub type OnStateFn = Arc<dyn Fn(&str, ConnectionState) + Send + Sync>;
pub type OnLocalCandidateFn = Arc<dyn Fn(LocalIceCandidate) + Send + Sync>;

struct ReceiverMeta {
    receiver_id: RTCRtpReceiverId,
    track: Arc<RemoteTrack>,
    codecs_by_pt: HashMap<u8, RtpCodecParameters>,
}

struct RtcPeerState {
    pc: RTCPeerConnection,
    signaling_state: SignalingState,
    connection_state: ConnectionState,
    local_ufrag: String,
    remote_ufrag: String,
    local_sdp: Option<String>,
    remote_sdp: Option<String>,
    current_remote_sdp: Option<String>,
    local_candidates_added: bool,
    receivers: HashMap<String, ReceiverMeta>,
    receiver_by_ssrc: HashMap<u32, RTCRtpReceiverId>,
    sender_pt_cache: HashMap<(RTCRtpSenderId, String), Option<u8>>,
    own_transceivers: HashMap<RTCRtpTransceiverId, bool>,
    kinds: HashMap<String, bool>,
    client_sendonly: HashSet<String>,
    next_ssrc: u32,
    signaling_busy: bool,
    deferred_removals: Vec<RTCRtpSenderId>,
}

impl RtcPeerState {
    fn drain_writes(&mut self) -> Vec<(BytesMut, SocketAddr)> {
        let mut out = Vec::new();
        while let Some(msg) = self.pc.poll_write() {
            out.push((msg.message, msg.transport.peer_addr));
        }
        out
    }

    fn note_remote_sections(&mut self, sdp: &str) {
        self.client_sendonly.clear();
        for section in sdp.split("\r\nm=").skip(1) {
            let Some(mid) = section.lines().find_map(|l| l.strip_prefix("a=mid:")) else {
                continue;
            };
            let mid = mid.trim();
            self.kinds
                .insert(mid.to_owned(), section.starts_with("video"));
            if section.lines().any(|l| l.trim() == "a=sendonly") {
                self.client_sendonly.insert(mid.to_owned());
            }
        }
    }

    fn add_track_would_hit_client_sendonly(&mut self, is_video: bool) -> bool {
        let tids: Vec<RTCRtpTransceiverId> = self.pc.get_transceivers().collect();
        for tid in tids {
            let Some(t) = self.pc.rtp_transceiver(tid) else {
                continue;
            };
            if t.stopped() || t.sender().is_some() {
                continue;
            }
            let mid = t.mid().clone();
            let kind = self
                .own_transceivers
                .get(&tid)
                .copied()
                .or_else(|| mid.as_ref().and_then(|m| self.kinds.get(m).copied()));
            if kind == Some(is_video) {
                return mid.is_some_and(|m| self.client_sendonly.contains(&m));
            }
        }
        false
    }

    fn resolve_sender_pt(&mut self, sender_id: RTCRtpSenderId, mime: &str) -> Option<u8> {
        let key = (sender_id, mime.to_ascii_lowercase());
        if let Some(&cached) = self.sender_pt_cache.get(&key) {
            return cached;
        }
        let found = self.pc.rtp_sender(sender_id).and_then(|mut s| {
            let params = s.get_parameters();
            params
                .rtp_parameters
                .codecs
                .iter()
                .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(mime))
                .or_else(|| params.rtp_parameters.codecs.first())
                .map(|c| c.payload_type)
        });
        if found.is_some() {
            self.sender_pt_cache.insert(key, found);
        }
        found
    }

    fn clear_codec_caches(&mut self) {
        self.sender_pt_cache.clear();
        for meta in self.receivers.values_mut() {
            meta.codecs_by_pt.clear();
        }
    }
}

#[derive(Default)]
struct CandidateState {
    seen: HashSet<String>,
    warned: bool,
    local_emitted: Vec<LocalIceCandidate>,
    on_local_candidate: Option<OnLocalCandidateFn>,
}

#[derive(Default)]
struct PeerCallbacks {
    on_track: Option<OnTrackFn>,
    on_rtcp: Option<OnRtcpFn>,
    on_state: Option<OnStateFn>,
    video_startup: Option<Arc<dyn Fn() + Send + Sync>>,
}

pub(crate) struct PeerInner {
    pub(crate) client_id: String,
    pc: Mutex<RtcPeerState>,
    signal_mu: Mutex<()>,
    socket: Arc<MediaUdpSocket>,
    local_candidate_lines: Vec<String>,
    remote_policy: RemoteIcePolicy,
    video_bounds: Mutex<VideoBounds>,
    media_policy: MediaPolicy,
    egress: Option<Arc<MediaEgressRegistry>>,
    bwe: Arc<SendSideBwe>,
    candidates: Mutex<CandidateState>,
    callbacks: Mutex<PeerCallbacks>,
    rtt_tracker: VideoRepairRttTracker,
    layer_tracks: AtomicI32,
    closed: AtomicBool,
}

impl PeerInner {
    fn send_datagrams(&self, datagrams: Vec<(BytesMut, SocketAddr)>) {
        for (data, to) in datagrams {
            if !self.remote_policy.permits(to.ip()) {
                continue;
            }
            let _ = self.socket.send_to(&data, to);
        }
    }

    pub(crate) fn local_ufrag(&self) -> String {
        self.pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_ufrag
            .clone()
    }

    pub(crate) fn remote_ufrag(&self) -> String {
        self.pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_ufrag
            .clone()
    }

    pub(crate) fn handle_datagram(&self, data: &[u8], from: SocketAddr) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if !self.remote_policy.permits(from.ip()) {
            return;
        }
        {
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.pc.handle_read(TaggedBytesMut {
                now: Instant::now(),
                transport: TransportContext {
                    local_addr: self.socket.local_addr(),
                    peer_addr: from,
                    ecn: None,
                    transport_protocol: TransportProtocol::UDP,
                },
                message: BytesMut::from(data),
            });
        }
        self.pump_events_and_flush();
    }

    pub(crate) fn poll_timeout_and_pump(&self, now: Instant) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        {
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            if st.pc.poll_timeout().is_some_and(|at| at <= now) {
                let _ = st.pc.handle_timeout(now);
            }
        }
        self.pump_events_and_flush();
    }

    pub(crate) fn pump_events_and_flush(&self) {
        let mut new_tracks: Vec<Arc<RemoteTrack>> = Vec::new();
        let mut state_changes: Vec<ConnectionState> = Vec::new();
        let mut rtcp_events: Vec<InboundRtcp> = Vec::new();
        let mut ice_candidates: Vec<LocalIceCandidate> = Vec::new();
        let outbound: Vec<(BytesMut, SocketAddr)>;

        {
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = st.pc.poll_event() {
                match ev {
                    RTCPeerConnectionEvent::OnSignalingStateChangeEvent(s) => {
                        st.signaling_state = SignalingState::from(s);
                    }
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(s) => {
                        let mapped = ConnectionState::from(s);
                        st.connection_state = mapped;
                        state_changes.push(mapped);
                    }
                    RTCPeerConnectionEvent::OnIceCandidateEvent(ice_ev) => {
                        if let Ok(json) = ice_ev.candidate.to_json()
                            && !json.candidate.is_empty()
                        {
                            ice_candidates.push(LocalIceCandidate {
                                candidate: json.candidate,
                                sdp_mid: json.sdp_mid.unwrap_or_else(|| "0".to_owned()),
                                sdp_mline_index: json.sdp_mline_index.unwrap_or(0),
                            });
                        }
                    }
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        let rid = init.rid.clone().unwrap_or_default();
                        if !rid.is_empty() {
                            let n = self.layer_tracks.fetch_add(1, Ordering::Relaxed) + 1;
                            if n as usize > MAX_REMOTE_RIDS {
                                if n as usize == MAX_REMOTE_RIDS + 1 {
                                    warn!(
                                        client_id = %self.client_id,
                                        limit = MAX_REMOTE_RIDS,
                                        "webrtc simulcast layer budget exhausted"
                                    );
                                }
                                continue;
                            }
                        }
                        let (is_video, codecs_by_pt, audio_level_ext_id, initial_codec) =
                            if let Some(mut recv) = st.pc.rtp_receiver(init.receiver_id) {
                                let is_video = recv.track().kind() == RtpCodecKind::Video;
                                let params = recv.get_parameters();
                                let mut map = HashMap::new();
                                for c in &params.rtp_parameters.codecs {
                                    let converted = RtpCodecParameters {
                                        capability: RtpCodecCapability {
                                            mime_type: c.rtp_codec.mime_type.clone(),
                                            clock_rate: c.rtp_codec.clock_rate,
                                            channels: c.rtp_codec.channels,
                                            sdp_fmtp_line: c.rtp_codec.sdp_fmtp_line.clone(),
                                            ..RtpCodecCapability::default()
                                        },
                                        payload_type: c.payload_type,
                                    };
                                    map.insert(c.payload_type, converted);
                                }
                                let ext_id = params
                                    .rtp_parameters
                                    .header_extensions
                                    .iter()
                                    .find(|e| e.uri == AUDIO_LEVEL_URI)
                                    .and_then(|e| u8::try_from(e.id).ok())
                                    .unwrap_or(0);
                                let first = map.values().next().cloned().unwrap_or_else(|| {
                                    RtpCodecParameters {
                                        capability: RtpCodecCapability {
                                            mime_type: if is_video {
                                                RTC_MIME_VP8.to_owned()
                                            } else {
                                                RTC_MIME_OPUS.to_owned()
                                            },
                                            clock_rate: if is_video { 90_000 } else { 48_000 },
                                            channels: if is_video { 0 } else { 2 },
                                            sdp_fmtp_line: String::new(),
                                            ..RtpCodecCapability::default()
                                        },
                                        payload_type: if is_video {
                                            96
                                        } else {
                                            MEDIA_OPUS_PAYLOAD_TYPE
                                        },
                                    }
                                });
                                (is_video, map, ext_id, first)
                            } else {
                                continue;
                            };

                        let track = Arc::new(RemoteTrack::new(
                            init.track_id.clone(),
                            init.stream_ids.clone(),
                            is_video,
                            rid,
                            init.ssrc,
                            audio_level_ext_id,
                            initial_codec,
                        ));
                        st.receiver_by_ssrc.insert(init.ssrc, init.receiver_id);
                        st.receivers.insert(
                            init.track_id.clone(),
                            ReceiverMeta {
                                receiver_id: init.receiver_id,
                                track: Arc::clone(&track),
                                codecs_by_pt,
                            },
                        );
                        new_tracks.push(track);
                    }
                    _ => {}
                }
            }

            while let Some(TaggedRTCMessage { message, .. }) = st.pc.poll_read() {
                match message {
                    RTCMessage::RtpPacket(track_id, rtc_pkt) => {
                        let ssrc = rtc_pkt.header.ssrc;
                        let pt = rtc_pkt.header.payload_type;
                        if let Some(meta) = st.receivers.get(&track_id) {
                            let recv_id = meta.receiver_id;
                            let track = Arc::clone(&meta.track);
                            let codec = if let Some(c) = meta.codecs_by_pt.get(&pt) {
                                Some(c.clone())
                            } else {
                                let looked_up = st.pc.rtp_receiver(recv_id).and_then(|mut r| {
                                    r.get_parameters()
                                        .rtp_parameters
                                        .codecs
                                        .iter()
                                        .find(|c| c.payload_type == pt)
                                        .map(|c| RtpCodecParameters {
                                            capability: RtpCodecCapability {
                                                mime_type: c.rtp_codec.mime_type.clone(),
                                                clock_rate: c.rtp_codec.clock_rate,
                                                channels: c.rtp_codec.channels,
                                                sdp_fmtp_line: c.rtp_codec.sdp_fmtp_line.clone(),
                                                ..RtpCodecCapability::default()
                                            },
                                            payload_type: c.payload_type,
                                        })
                                });
                                if let Some(ref c) = looked_up
                                    && let Some(m) = st.receivers.get_mut(&track_id)
                                {
                                    m.codecs_by_pt.insert(pt, c.clone());
                                }
                                looked_up
                            };
                            st.receiver_by_ssrc.insert(ssrc, recv_id);
                            track.push(from_rtc_rtp(&rtc_pkt), codec);
                        }
                    }
                    RTCMessage::RtcpPacket(_, packets) => {
                        for packet in packets {
                            if let Some(pli) =
                                packet.as_any().downcast_ref::<PictureLossIndication>()
                            {
                                rtcp_events.push(InboundRtcp::Pli {
                                    media_ssrc: pli.media_ssrc,
                                });
                            } else if let Some(fir) =
                                packet.as_any().downcast_ref::<FullIntraRequest>()
                            {
                                rtcp_events.push(InboundRtcp::Fir {
                                    media_ssrcs: fir.fir.iter().map(|e| e.ssrc).collect(),
                                });
                            } else if let Some(rr) =
                                packet.as_any().downcast_ref::<RtcReceiverReport>()
                            {
                                let reports = rr
                                    .reports
                                    .iter()
                                    .map(|r| ReceptionReport {
                                        ssrc: r.ssrc,
                                        fraction_lost: r.fraction_lost,
                                        total_lost: r.total_lost,
                                        jitter: r.jitter,
                                        last_sender_report: r.last_sender_report,
                                        delay: r.delay,
                                    })
                                    .collect();
                                rtcp_events.push(InboundRtcp::ReceiverReports(reports));
                            } else if let Some(sr) =
                                packet.as_any().downcast_ref::<RtcSenderReport>()
                                && !sr.reports.is_empty()
                            {
                                let reports = sr
                                    .reports
                                    .iter()
                                    .map(|r| ReceptionReport {
                                        ssrc: r.ssrc,
                                        fraction_lost: r.fraction_lost,
                                        total_lost: r.total_lost,
                                        jitter: r.jitter,
                                        last_sender_report: r.last_sender_report,
                                        delay: r.delay,
                                    })
                                    .collect();
                                rtcp_events.push(InboundRtcp::ReceiverReports(reports));
                            }
                        }
                    }
                    _ => {}
                }
            }

            outbound = st.drain_writes();
        }

        self.send_datagrams(outbound);

        if !ice_candidates.is_empty() {
            let cb = {
                let mut c = self.candidates.lock().unwrap_or_else(|e| e.into_inner());
                c.local_emitted.extend(ice_candidates.iter().cloned());
                c.on_local_candidate.clone()
            };
            if let Some(cb) = cb {
                for cand in ice_candidates {
                    cb(cand);
                }
            }
        }

        let (on_track, on_rtcp, on_state, video_startup) = {
            let cbs = self.callbacks.lock().unwrap_or_else(|e| e.into_inner());
            (
                cbs.on_track.clone(),
                cbs.on_rtcp.clone(),
                cbs.on_state.clone(),
                cbs.video_startup.clone(),
            )
        };

        for state in state_changes {
            if state == ConnectionState::Connected
                && let Some(ref startup) = video_startup
            {
                startup();
            }
            if let Some(ref cb) = on_state {
                cb(&self.client_id, state);
            }
        }
        if let Some(ref cb) = on_track {
            for track in new_tracks {
                cb(track);
            }
        }
        if let Some(ref cb) = on_rtcp {
            for rtcp in rtcp_events {
                cb(rtcp);
            }
        }
    }

    fn emit_local_host_candidates(&self) {
        let mut to_emit = Vec::new();
        for line in &self.local_candidate_lines {
            to_emit.push(LocalIceCandidate {
                candidate: line.clone(),
                sdp_mid: "0".to_owned(),
                sdp_mline_index: 0,
            });
        }
        if to_emit.is_empty() {
            return;
        }
        let cb = {
            let mut c = self.candidates.lock().unwrap_or_else(|e| e.into_inner());
            c.local_emitted.extend(to_emit.iter().cloned());
            c.on_local_candidate.clone()
        };
        if let Some(cb) = cb {
            for cand in to_emit {
                cb(cand);
            }
        }
    }

    fn admit_candidates(&self, candidates: &[String]) -> Result<(), PeerError> {
        let mut c = self.candidates.lock().unwrap_or_else(|e| e.into_inner());
        let mut fresh = HashSet::new();
        for cand in candidates {
            if !c.seen.contains(cand) {
                fresh.insert(cand.clone());
            }
        }
        if c.seen.len() + fresh.len() > MAX_REMOTE_ICE_CANDIDATES {
            let warn_now = !c.warned;
            c.warned = true;
            drop(c);
            if warn_now {
                warn!(
                    client_id = %self.client_id,
                    limit = MAX_REMOTE_ICE_CANDIDATES,
                    "webrtc remote ice candidate budget exhausted"
                );
            }
            return Err(PeerError::TooManyIceCandidates);
        }
        for cand in fresh {
            c.seen.insert(cand);
        }
        Ok(())
    }

    fn set_video_bounds_codec_preferences_locked(
        &self,
        st: &mut RtcPeerState,
    ) -> Result<(), PeerError> {
        let bounds = *self.video_bounds.lock().unwrap_or_else(|e| e.into_inner());
        let macroblocks = ((bounds.width + 15) / 16) * ((bounds.height + 15) / 16);

        let offered = if st.signaling_state == SignalingState::HaveRemoteOffer
            && let Some(ref remote) = st.remote_sdp
        {
            inspect_offered_video_sections(remote).map_err(PeerError::Other)?
        } else {
            crate::sdp_helpers::OfferedVideoSections::default()
        };
        let (orders, inactive_offers) = (offered.orders, offered.inactive);

        let tids: Vec<RTCRtpTransceiverId> = st.pc.get_transceivers().collect();
        for tid in tids {
            let (is_video, mid, direction, receiver_codecs) = {
                let Some(t) = st.pc.rtp_transceiver(tid) else {
                    continue;
                };
                let Some(recv_id) = t.receiver() else {
                    continue;
                };
                let mid = t.mid().clone().unwrap_or_default();
                let dir = t.direction();
                let Some(mut recv) = st.pc.rtp_receiver(recv_id) else {
                    continue;
                };
                let is_video = recv.track().kind() == RtpCodecKind::Video;
                let codecs = recv.get_parameters().rtp_parameters.codecs.clone();
                (is_video, mid, dir, codecs)
            };
            if !is_video
                || direction == RTCRtpTransceiverDirection::Sendonly
                || (receiver_codecs.is_empty() && bounds.is_zero())
            {
                continue;
            }
            let mut crate_codecs: Vec<RtpCodecParameters> = receiver_codecs
                .iter()
                .map(|c| RtpCodecParameters {
                    capability: RtpCodecCapability {
                        mime_type: c.rtp_codec.mime_type.clone(),
                        clock_rate: c.rtp_codec.clock_rate,
                        channels: c.rtp_codec.channels,
                        sdp_fmtp_line: c.rtp_codec.sdp_fmtp_line.clone(),
                        ..RtpCodecCapability::default()
                    },
                    payload_type: c.payload_type,
                })
                .collect();
            if let Some(order) = orders.get(&mid) {
                let rank = |pt: u8| {
                    let s = pt.to_string();
                    order
                        .iter()
                        .position(|p| p == &s)
                        .map_or(order.len() + 1, |i| i + 1)
                };
                crate_codecs.sort_by_key(|c| rank(c.payload_type));
            }
            let vp8_only = bounds != VideoBounds::default() && !self.media_policy.e2ee;
            let admitted = admitted_video_formats(&crate_codecs, vp8_only);
            if admitted.is_empty() {
                let mut inactive = direction == RTCRtpTransceiverDirection::Inactive;
                if let Some(&offered_inactive) = inactive_offers.get(&mid) {
                    inactive = inactive && offered_inactive;
                }
                if inactive {
                    continue;
                }
                return Err(PeerError::Other("no admitted video codec".to_owned()));
            }
            let rtc_admitted: Vec<RTCRtpCodecParameters> = admitted
                .into_iter()
                .map(|mut c| {
                    if c.capability.mime_type.eq_ignore_ascii_case(RTC_MIME_VP8) {
                        c.capability.sdp_fmtp_line = if macroblocks > 0 {
                            format!("max-fs={macroblocks}")
                        } else {
                            String::new()
                        };
                    }
                    let existing_fb = receiver_codecs
                        .iter()
                        .find(|orig| orig.payload_type == c.payload_type)
                        .map(|orig| orig.rtp_codec.rtcp_feedback.clone())
                        .unwrap_or_default();
                    RTCRtpCodecParameters {
                        rtp_codec: RTCRtpCodec {
                            mime_type: c.capability.mime_type,
                            clock_rate: c.capability.clock_rate,
                            channels: c.capability.channels,
                            sdp_fmtp_line: c.capability.sdp_fmtp_line,
                            rtcp_feedback: existing_fb,
                        },
                        payload_type: c.payload_type,
                    }
                })
                .collect();
            if let Some(mut t) = st.pc.rtp_transceiver(tid) {
                t.set_codec_preferences(rtc_admitted)
                    .map_err(|e| PeerError::Other(format!("setting video receiver bounds: {e}")))?;
            }
        }
        Ok(())
    }

    fn flush_deferred_removals_locked(st: &mut RtcPeerState) {
        if st.signaling_busy
            || st.signaling_state != SignalingState::Stable
            || st.deferred_removals.is_empty()
        {
            return;
        }
        let removals = std::mem::take(&mut st.deferred_removals);
        for sender_id in removals {
            let _ = st.pc.remove_track(sender_id);
        }
    }
}

/// Thread-safe live WebRTC peer connection wrapper built on `rtc` 0.21.5
/// (`peer.go:PeerConnectionWrapper`).
pub struct PeerConnectionWrapper {
    pub(crate) inner: Arc<PeerInner>,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl PeerConnectionWrapper {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        client_id: String,
        pc: RTCPeerConnection,
        socket: Arc<MediaUdpSocket>,
        local_candidate_lines: Vec<String>,
        remote_policy: RemoteIcePolicy,
        video_bounds: VideoBounds,
        media_policy: MediaPolicy,
        egress: Option<Arc<MediaEgressRegistry>>,
        state_hook: Option<OnStateFn>,
        spawn_own_driver: bool,
    ) -> Self {
        let initial_ssrc = 0x4e58_0000u32
            ^ (client_id.bytes().fold(0u32, |acc, b| {
                acc.wrapping_mul(31).wrapping_add(u32::from(b))
            }) & 0x00ff_ff00);
        let bwe = Arc::new(SendSideBwe::new(SendSideBweConfig {
            pacer: Some(Arc::new(NoOpPacer::new())),
            ..SendSideBweConfig::default()
        }));
        let inner = Arc::new(PeerInner {
            client_id,
            pc: Mutex::new(RtcPeerState {
                pc,
                signaling_state: SignalingState::Stable,
                connection_state: ConnectionState::New,
                local_ufrag: String::new(),
                remote_ufrag: String::new(),
                local_sdp: None,
                remote_sdp: None,
                current_remote_sdp: None,
                local_candidates_added: false,
                receivers: HashMap::new(),
                receiver_by_ssrc: HashMap::new(),
                sender_pt_cache: HashMap::new(),
                own_transceivers: HashMap::new(),
                kinds: HashMap::new(),
                client_sendonly: HashSet::new(),
                next_ssrc: initial_ssrc,
                signaling_busy: false,
                deferred_removals: Vec::new(),
            }),
            signal_mu: Mutex::new(()),
            socket,
            local_candidate_lines,
            remote_policy,
            video_bounds: Mutex::new(video_bounds),
            media_policy,
            egress,
            bwe,
            candidates: Mutex::new(CandidateState::default()),
            callbacks: Mutex::new(PeerCallbacks {
                on_state: state_hook,
                ..PeerCallbacks::default()
            }),
            rtt_tracker: VideoRepairRttTracker::new(),
            layer_tracks: AtomicI32::new(0),
            closed: AtomicBool::new(false),
        });

        let driver = if spawn_own_driver {
            let worker_inner = Arc::clone(&inner);
            Some(thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while !worker_inner.closed.load(Ordering::Acquire) {
                    match worker_inner.socket.recv_from(&mut buf) {
                        Ok((n, from)) => {
                            worker_inner.handle_datagram(&buf[..n], from);
                        }
                        Err(_) => {
                            worker_inner.poll_timeout_and_pump(Instant::now());
                        }
                    }
                }
            }))
        } else {
            None
        };

        Self {
            inner,
            driver: Mutex::new(driver),
        }
    }

    pub fn client_id(&self) -> &str {
        &self.inner.client_id
    }

    pub fn local_udp_addr(&self) -> SocketAddr {
        self.inner.socket.local_addr()
    }

    pub fn signaling_state(&self) -> SignalingState {
        self.inner
            .pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .signaling_state
    }

    pub fn connection_state(&self) -> ConnectionState {
        self.inner
            .pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connection_state
    }

    pub fn remote_description(&self) -> Option<String> {
        self.inner
            .pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_sdp
            .clone()
    }

    pub fn current_remote_description(&self) -> Option<String> {
        self.inner
            .pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .current_remote_sdp
            .clone()
    }

    pub fn local_description(&self) -> Option<String> {
        self.inner
            .pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_sdp
            .clone()
    }

    pub fn egress(&self) -> Option<&Arc<MediaEgressRegistry>> {
        self.inner.egress.as_ref()
    }

    /// Current GCC send-side target bitrate estimate in bits/s (`noxa-mediacc-gcc`).
    pub fn target_bitrate_bps(&self) -> i64 {
        self.inner.bwe.get_target_bitrate()
    }

    /// Accesses this peer's GCC send-side bandwidth estimator.
    pub fn bwe(&self) -> &Arc<SendSideBwe> {
        &self.inner.bwe
    }

    pub fn video_bounds(&self) -> VideoBounds {
        *self
            .inner
            .video_bounds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    pub fn media_policy(&self) -> MediaPolicy {
        self.inner.media_policy
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
    }

    pub fn set_on_track(&self, cb: OnTrackFn) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_track = Some(cb);
    }

    pub fn set_on_rtcp(&self, cb: OnRtcpFn) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_rtcp = Some(cb);
    }

    pub fn set_on_local_candidate(&self, cb: OnLocalCandidateFn) {
        let existing = {
            let mut c = self
                .inner
                .candidates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            c.on_local_candidate = Some(Arc::clone(&cb));
            c.local_emitted.clone()
        };
        for cand in existing {
            cb(cand);
        }
    }

    pub fn set_video_startup_handler(&self, cb: Arc<dyn Fn() + Send + Sync>) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .video_startup = Some(cb);
    }

    /// Returns all locally emitted ICE candidates collected so far.
    pub fn local_candidates(&self) -> Vec<LocalIceCandidate> {
        self.inner
            .candidates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_emitted
            .clone()
    }

    /// Applies a remote offer SDP, generates and sets the local answer SDP,
    /// and returns the answer SDP (`peer.go:HandleOffer`).
    pub fn handle_offer(&self, sdp: &str) -> Result<String, PeerError> {
        self.handle_offer_with_bounds(sdp, None)
    }

    /// Applies a remote offer SDP, optionally refreshing receiver video bounds
    /// before answering (`peer.go:handleOffer`).
    pub fn handle_offer_with_bounds(
        &self,
        sdp: &str,
        bounds: Option<VideoBounds>,
    ) -> Result<String, PeerError> {
        let _sig = self
            .inner
            .signal_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            return Err(PeerError::Other("peer connection closed".to_owned()));
        }

        let current_ufrag = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.signaling_busy = true;
            if st.signaling_state == SignalingState::HaveLocalOffer {
                st.signaling_busy = false;
                return Err(PeerError::OfferCollision);
            }
            st.remote_ufrag.clone()
        };

        let result = (|| -> Result<String, PeerError> {
            check_remote_sdp_budget(sdp)?;
            let candidates = description_candidates(sdp);
            let restart = offer_restarts_ice(sdp, &current_ufrag);
            if !restart {
                self.inner.admit_candidates(&candidates)?;
            }

            let offer = RTCSessionDescription::offer(sdp.to_owned())
                .map_err(|e| PeerError::Other(format!("setting remote offer: {e}")))?;

            let now = Instant::now();
            let mut emit_host = false;
            let answer_sdp = {
                let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
                st.note_remote_sections(sdp);
                let set_res = st.pc.set_remote_description(now, offer);
                let new_ufrag = extract_sdp_ufrag(sdp).unwrap_or_default();
                if restart {
                    let restarted = !new_ufrag.is_empty() && new_ufrag != current_ufrag;
                    let mut c = self
                        .inner
                        .candidates
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if restarted {
                        c.seen.clear();
                        c.warned = false;
                    }
                    for cand in &candidates {
                        c.seen.insert(cand.clone());
                    }
                }
                if let Err(e) = set_res {
                    return Err(PeerError::Other(format!("setting remote offer: {e}")));
                }
                st.signaling_state = SignalingState::HaveRemoteOffer;
                st.remote_sdp = Some(sdp.to_owned());
                if !new_ufrag.is_empty() {
                    st.remote_ufrag = new_ufrag;
                }
                if !st.local_candidates_added {
                    for line in &self.inner.local_candidate_lines {
                        let _ = st.pc.add_local_candidate(RTCIceCandidateInit {
                            candidate: line.clone(),
                            ..Default::default()
                        });
                    }
                    st.local_candidates_added = true;
                    emit_host = true;
                }
                if let Some(b) = bounds {
                    *self
                        .inner
                        .video_bounds
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = b;
                }
                if let Err(e) = self
                    .inner
                    .set_video_bounds_codec_preferences_locked(&mut st)
                {
                    return Err(PeerError::PeerReset(e.to_string()));
                }
                let answer = st
                    .pc
                    .create_answer(None)
                    .map_err(|e| PeerError::PeerReset(format!("creating answer: {e}")))?;
                st.pc
                    .set_local_description(now, answer)
                    .map_err(|e| PeerError::PeerReset(format!("setting local answer: {e}")))?;
                let local_sdp = st.pc.local_description().map(|d| d.sdp).unwrap_or_default();
                if let Some(ufrag) = extract_sdp_ufrag(&local_sdp) {
                    st.local_ufrag = ufrag;
                }
                st.local_sdp = Some(local_sdp.clone());
                st.current_remote_sdp = Some(sdp.to_owned());
                st.signaling_state = SignalingState::Stable;
                st.clear_codec_caches();
                local_sdp
            };

            if emit_host {
                self.inner.emit_local_host_candidates();
            }
            Ok(answer_sdp)
        })();

        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.signaling_busy = false;
            PeerInner::flush_deferred_removals_locked(&mut st);
        }

        self.inner.pump_events_and_flush();
        if let Ok(ref ans) = result {
            info!(
                client_id = %self.inner.client_id,
                sdp_len = ans.len(),
                "webrtc offer handled"
            );
        }
        result
    }

    /// Applies a remote answer SDP to an outstanding local offer (`peer.go:HandleAnswer`).
    pub fn handle_answer(&self, sdp: &str) -> Result<(), PeerError> {
        let _sig = self
            .inner
            .signal_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            return Err(PeerError::Other("peer connection closed".to_owned()));
        }

        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.signaling_busy = true;
        }

        let result = (|| -> Result<(), PeerError> {
            check_remote_sdp_budget(sdp)?;
            let candidates = description_candidates(sdp);
            self.inner.admit_candidates(&candidates)?;

            let answer = RTCSessionDescription::answer(sdp.to_owned())
                .map_err(|e| PeerError::Other(format!("setting remote answer: {e}")))?;
            let now = Instant::now();
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.pc
                .set_remote_description(now, answer)
                .map_err(|e| PeerError::Other(format!("setting remote answer: {e}")))?;
            if let Some(ufrag) = extract_sdp_ufrag(sdp) {
                st.remote_ufrag = ufrag;
            }
            st.remote_sdp = Some(sdp.to_owned());
            st.current_remote_sdp = Some(sdp.to_owned());
            st.signaling_state = SignalingState::Stable;
            st.clear_codec_caches();
            Ok(())
        })();

        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.signaling_busy = false;
            PeerInner::flush_deferred_removals_locked(&mut st);
        }

        self.inner.pump_events_and_flush();
        if result.is_ok() {
            info!(
                client_id = %self.inner.client_id,
                sdp_len = sdp.len(),
                "webrtc answer handled"
            );
        }
        result
    }

    /// Creates and commits a local offer SDP (renegotiation or client initial
    /// offer), stabilizing RTP header extension IDs against remote SDP
    /// (`peer.go:CreateOffer`).
    pub fn create_offer(&self) -> Result<String, PeerError> {
        let _sig = self
            .inner
            .signal_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.is_closed() {
            return Err(PeerError::Other("peer connection closed".to_owned()));
        }

        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            if st.signaling_state != SignalingState::Stable {
                return Err(PeerError::Other(format!(
                    "signaling state {:?} is not stable",
                    st.signaling_state
                )));
            }
            st.signaling_busy = true;
        }

        let mut emit_host = false;
        let result = (|| -> Result<String, PeerError> {
            let now = Instant::now();
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            if !st.local_candidates_added {
                for line in &self.inner.local_candidate_lines {
                    let _ = st.pc.add_local_candidate(RTCIceCandidateInit {
                        candidate: line.clone(),
                        ..Default::default()
                    });
                }
                st.local_candidates_added = true;
                emit_host = true;
            }
            self.inner
                .set_video_bounds_codec_preferences_locked(&mut st)?;
            let offer = st
                .pc
                .create_offer(None)
                .map_err(|e| PeerError::Other(format!("creating offer: {e}")))?;
            let remote_sdp = st.remote_sdp.clone().unwrap_or_default();
            let wire_sdp = if remote_sdp.is_empty() {
                offer.sdp.clone()
            } else {
                stabilize_offer_extensions(&offer.sdp, &remote_sdp).map_err(PeerError::Other)?
            };
            st.pc
                .set_local_description(now, offer)
                .map_err(|e| PeerError::Other(format!("setting local offer: {e}")))?;
            let local_sdp = st
                .pc
                .local_description()
                .map(|d| d.sdp)
                .unwrap_or_else(|| wire_sdp.clone());
            if let Some(ufrag) = extract_sdp_ufrag(&local_sdp) {
                st.local_ufrag = ufrag;
            }
            st.local_sdp = Some(local_sdp);
            st.signaling_state = SignalingState::HaveLocalOffer;
            Ok(wire_sdp)
        })();

        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.signaling_busy = false;
            PeerInner::flush_deferred_removals_locked(&mut st);
        }

        if emit_host {
            self.inner.emit_local_host_candidates();
        }
        self.inner.pump_events_and_flush();
        result
    }

    /// Adds a trickled remote ICE candidate, enforcing candidate budget and
    /// [`RemoteIcePolicy`] SSRF filtering (`peer.go:AddICECandidate`).
    pub fn add_ice_candidate(
        &self,
        candidate: &str,
        sdp_mid: Option<&str>,
        sdp_mline_index: Option<u16>,
    ) -> Result<(), PeerError> {
        if self.is_closed() {
            return Err(PeerError::Other("peer connection closed".to_owned()));
        }
        if !candidate.is_empty() {
            self.inner.admit_candidates(&[candidate.to_owned()])?;
            if let Some(ip) = candidate_ip(candidate)
                && !self.inner.remote_policy.permits(ip)
            {
                debug!(
                    client_id = %self.inner.client_id,
                    %ip,
                    "webrtc remote ICE candidate rejected by SSRF policy"
                );
                return Ok(());
            }
        }
        let init = RTCIceCandidateInit {
            candidate: candidate.to_owned(),
            sdp_mid: sdp_mid.map(str::to_owned),
            sdp_mline_index,
            ..Default::default()
        };
        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            if let Err(e) = st.pc.add_remote_candidate(init) {
                warn!(
                    client_id = %self.inner.client_id,
                    candidate,
                    error = %e,
                    "webrtc failed to add remote ice candidate"
                );
            }
        }
        self.inner.pump_events_and_flush();
        Ok(())
    }

    /// Adds a local outbound RTP track to this peer connection (`peer.go:AddTrack`).
    pub fn add_track(
        &self,
        stream_id: &str,
        track_id: &str,
        is_video: bool,
        codec: RtpCodecCapability,
        strip_extensions: bool,
    ) -> Result<Arc<LocalTrack>, PeerError> {
        let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
        st.next_ssrc = st.next_ssrc.wrapping_add(1);
        if st.next_ssrc == 0 {
            st.next_ssrc = 1;
        }
        let ssrc = st.next_ssrc;
        let track = MediaStreamTrack::new(
            stream_id.to_owned(),
            track_id.to_owned(),
            track_id.to_owned(),
            if is_video {
                RtpCodecKind::Video
            } else {
                RtpCodecKind::Audio
            },
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                ..Default::default()
            }],
        );
        let sender_id = if st.add_track_would_hit_client_sendonly(is_video) {
            st.pc
                .add_transceiver_from_track(track, None)
                .map(RTCRtpSenderId::from)
        } else {
            st.pc.add_track(track)
        }
        .map_err(|e| PeerError::Other(format!("adding track: {e}")))?;

        st.own_transceivers.insert(sender_id.into(), is_video);
        Ok(Arc::new(LocalTrack {
            inner: Arc::clone(&self.inner),
            sender_id,
            ssrc,
            track_id: track_id.to_owned(),
            stream_id: stream_id.to_owned(),
            codec,
            strip_extensions,
            closed: AtomicBool::new(false),
        }))
    }

    /// Removes an outbound sender, deferring removal if signaling is currently
    /// busy or non-stable (`peer.go:removeSender`).
    pub fn remove_sender(&self, sender_id: RTCRtpSenderId) {
        let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
        if st.signaling_busy || st.signaling_state != SignalingState::Stable {
            st.deferred_removals.push(sender_id);
            return;
        }
        let _ = st.pc.remove_track(sender_id);
    }

    /// Sends an RTCP Picture Loss Indication (PLI) for `media_ssrc`
    /// (`peer.go:WriteRTCP`).
    pub fn write_rtcp_pli(&self, media_ssrc: u32) -> Result<(), PeerError> {
        if self.is_closed() {
            return Err(PeerError::Other("peer connection closed".to_owned()));
        }
        let now = Instant::now();
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let recv_id = st
                .receiver_by_ssrc
                .get(&media_ssrc)
                .copied()
                .or_else(|| {
                    st.receivers
                        .values()
                        .find(|m| m.track.is_video())
                        .map(|m| m.receiver_id)
                })
                .ok_or_else(|| PeerError::Other("no matching receiver for PLI".to_owned()))?;
            let mut recv = st
                .pc
                .rtp_receiver(recv_id)
                .ok_or_else(|| PeerError::Other("receiver unavailable".to_owned()))?;
            recv.write_rtcp(
                now,
                vec![Box::new(PictureLossIndication {
                    sender_ssrc: 0,
                    media_ssrc,
                })],
            )
            .map_err(|e| PeerError::Other(format!("write PLI: {e}")))?;
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound);
        Ok(())
    }

    /// Sends an RTCP Full Intra Request (FIR) for `media_ssrc`.
    pub fn write_rtcp_fir(&self, media_ssrc: u32, seq_nr: u8) -> Result<(), PeerError> {
        if self.is_closed() {
            return Err(PeerError::Other("peer connection closed".to_owned()));
        }
        let now = Instant::now();
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let recv_id = st
                .receiver_by_ssrc
                .get(&media_ssrc)
                .copied()
                .or_else(|| {
                    st.receivers
                        .values()
                        .find(|m| m.track.is_video())
                        .map(|m| m.receiver_id)
                })
                .ok_or_else(|| PeerError::Other("no matching receiver for FIR".to_owned()))?;
            let mut recv = st
                .pc
                .rtp_receiver(recv_id)
                .ok_or_else(|| PeerError::Other("receiver unavailable".to_owned()))?;
            recv.write_rtcp(
                now,
                vec![Box::new(FullIntraRequest {
                    sender_ssrc: 0,
                    media_ssrc,
                    fir: vec![FirEntry {
                        ssrc: media_ssrc,
                        sequence_number: seq_nr,
                    }],
                })],
            )
            .map_err(|e| PeerError::Other(format!("write FIR: {e}")))?;
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound);
        Ok(())
    }

    /// Reads per-outbound-track RTCP Receiver Report measurements
    /// (`peer.go:ReceiverReports`).
    pub fn receiver_reports(&self) -> Vec<ReceiverReportStats> {
        let report = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.pc.get_stats(Instant::now(), StatsSelector::None)
        };
        let now = now_time();
        let mut out = Vec::new();
        for entry in report.iter() {
            if let RTCStatsReportEntry::RemoteInboundRtp(stat) = entry {
                let ssrc = stat.received_rtp_stream_stats.rtp_stream_stats.ssrc;
                let kind = stat
                    .received_rtp_stream_stats
                    .rtp_stream_stats
                    .kind
                    .to_string();
                let mut rtt_ns = (stat.round_trip_time * (SECOND as f64)) as i64;
                if let Some(ref egress) = self.inner.egress
                    && let Some(measured) = egress.round_trip(ssrc, now)
                {
                    rtt_ns = measured;
                }
                out.push(ReceiverReportStats {
                    ssrc,
                    kind,
                    packets_lost: stat.received_rtp_stream_stats.packets_lost as i32,
                    fraction_lost: stat.fraction_lost,
                    jitter_ns: (stat.received_rtp_stream_stats.jitter * (SECOND as f64)) as i64,
                    rtt_ns,
                });
            }
        }
        out
    }

    /// Requests an on-demand ICE RTT lookup rate-limited to 1 query/sec
    /// (`peer_video_repair_rtt.go:RequestVideoRepairRTT`).
    pub fn request_video_repair_rtt(&self) -> Option<VideoRepairRttHandle> {
        let inner = Arc::clone(&self.inner);
        self.inner.rtt_tracker.request(now_time, move || {
            let mut st = inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            if st.connection_state != ConnectionState::Connected {
                return (0, noxa_gocompat_time::Time::default());
            }
            let report = st.pc.get_stats(Instant::now(), StatsSelector::None);
            let mut samples = Vec::new();
            let mut selected: Option<IceCandidatePairSample> = None;
            let now = now_time();
            let now_ms = (now.unix_nano() as f64) / (crate::rtp::MILLISECOND as f64);
            for entry in report.iter() {
                if let RTCStatsReportEntry::IceCandidatePair(pair) = entry {
                    let sample = IceCandidatePairSample {
                        local_candidate_id: pair.local_candidate_id.clone(),
                        remote_candidate_id: pair.remote_candidate_id.clone(),
                        succeeded: pair.state == RTCStatsIceCandidatePairState::Succeeded,
                        responses_received: pair.responses_received,
                        current_rtt_seconds: pair.current_round_trip_time,
                        last_response_ms: if pair.responses_received > 0 {
                            now_ms
                        } else {
                            0.0
                        },
                    };
                    if pair.nominated && sample.succeeded {
                        selected = Some(sample.clone());
                    }
                    samples.push(sample);
                }
            }
            let Some(sel) = selected else {
                return (0, noxa_gocompat_time::Time::default());
            };
            video_repair_rtt_from_stats(&sel, &sel, &samples, now)
        })
    }

    /// Closes the peer connection, stops any per-peer driver thread, and wakes
    /// all blocked remote track readers (`peer.go:Close`).
    pub fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.inner.rtt_tracker.close();
        let _ = self.inner.bwe.close();
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.pc.close();
            st.signaling_state = SignalingState::Closed;
            st.connection_state = ConnectionState::Closed;
            for meta in st.receivers.values() {
                meta.track.close();
            }
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound);
        if let Some(handle) = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for PeerConnectionWrapper {
    fn drop(&mut self) {
        self.close();
    }
}
