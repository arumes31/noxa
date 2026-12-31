//! Live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`) WebRTC peer connection
//! wrapper, local/remote RTP track adapters, SDP budget & bounds enforcement,
//! and sans-IO UDP event pump (`peer.go`, `peer_video_bounds.go`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use noxa_mediacc_gcc::{
    NoOpPacer, RtcpPacket as GccRtcpPacket, SendSideBwe, SendSideBweConfig, TRANSPORT_CC_URI,
};
use rtc::dtls::extension::extension_use_srtp::SrtpProtectionProfile;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{
    Attribute, AttributedPacket, Interceptor, NackResponderBuilder, Packet, Registry, Slot,
    StreamInfo, TaggedPacket,
};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::certificate::RTCCertificate;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_rtcp_reports, configure_twcc_receiver_only,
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
use rtc::rtcp::transport_feedbacks::transport_layer_cc::{
    PacketStatusChunk as RtcTwccChunk, SymbolTypeTcc, TransportLayerCc as RtcTransportLayerCc,
};
use rtc::rtcp::transport_feedbacks::transport_layer_nack::{
    NackPair as RtcNackPair, TransportLayerNack as RtcTransportLayerNack,
};
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RTCRtpHeaderExtensionCapability, RtpCodecKind,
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
use crate::diagnostics::{
    SelectedStreamRoute, StreamRouteUnavailableError, validate_stream_route_candidate,
};
use crate::media_delivery::{MediaWriteError, TrackWriter};
use crate::media_egress::{
    EgressLookup, MediaEgressRegistry, MediaEgressStream, MediaPacketKind, MediaTerminalDropReason,
};
use crate::media_feedback::{
    RepairNackFilter, RepairReceiptToken, bounded_transport_feedback, observe_repair_receipt,
};
use crate::media_pacer::{MEDIA_INITIAL_BITRATE, MediaPacer};
use crate::media_socket::{MEDIA_OPUS_PAYLOAD_TYPE, MediaUdpSocket};
use crate::peer_video_repair_rtt::{
    IceCandidatePairSample, VideoRepairRttHandle, VideoRepairRttTracker,
    video_repair_rtt_from_stats,
};
use crate::remote_ice_policy::RemoteIcePolicy;
use crate::rtp::{
    MIME_TYPE_H265, ReceptionReport, RtpCodecCapability, RtpCodecParameters, RtpHeader, RtpPacket,
    SECOND, SenderReport, now_time,
};
use crate::sdp_helpers::{
    MAX_REMOTE_ICE_CANDIDATES, MAX_REMOTE_RIDS, PeerError, candidate_ip, check_remote_sdp_budget,
    description_candidates, extract_sdp_pwd, extract_sdp_ufrag, filter_sdp_candidates,
    inspect_offered_video_sections, offer_restarts_ice, stabilize_offer_extensions,
};
use crate::upstream_feedback::{FeedbackOutcome, UpstreamFeedback};
use crate::upstream_timing_diagnostic::{TwccChunk, TwccFeedback, TwccRecvDelta};

use crate::video_startup::VideoReceiverRecoveryState;
use noxa_webrtc_nackgen::{
    Config as NackConfig, Generator, NackPair, RtcpFeedback, TransportLayerNack,
    stream_supports_nack,
};

/// Monotonic per-instance peer ID used to namespace egress registry bindings.
static NEXT_PEER_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
/// Process-wide collision-free SSRC allocator for local outbound tracks.
static NEXT_GLOBAL_SSRC: AtomicU32 = AtomicU32::new(0x4e58_0001);

fn allocate_global_ssrc() -> u32 {
    loop {
        let ssrc = NEXT_GLOBAL_SSRC.fetch_add(1, Ordering::Relaxed);
        if ssrc != 0 {
            return ssrc;
        }
    }
}

/// Maximum locally emitted ICE candidates cached for replay on late callbacks.
const MAX_LOCAL_EMITTED_CANDIDATES: usize = 128;
/// Receive buffer size for per-peer UDP sockets (large enough for DTLS chains).
const PEER_UDP_RECV_BUF_SIZE: usize = 16384;
/// Maximum per-SSRC sequence-to-ticket entries retained for RFC 4588 RTX authorization.
const MAX_RTX_TICKET_MAP_PER_SSRC: usize = VIDEO_RESEND_PACKETS as usize;
/// Sent video packets kept per output for a resend (`engine_video_runtime.go`).
const VIDEO_RESEND_PACKETS: u16 = 4096;
/// Longest wait of a packet whose permission gate is locked (`mediaAudioLifetime`).
const BUSY_GATE_WAIT: Duration = Duration::from_millis(100);
/// Pause between two tries at a locked permission gate (`mediaAudioBusyRetry`).
const BUSY_GATE_RETRY: Duration = Duration::from_millis(1);
/// Packets that may wait at locked permission gates per peer.
const BUSY_GATE_PACKETS: usize = 512;
/// Cadence of the timers of a peer with its own socket.
const PEER_POLL_INTERVAL: Duration = Duration::from_millis(5);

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
    Pli {
        media_ssrc: u32,
    },
    Fir {
        media_ssrcs: Vec<u32>,
    },
    ReceiverReports(Vec<ReceptionReport>),
    /// Pairs the capture clock of a received track with its RTP time.
    SenderReport {
        report: SenderReport,
        clock_rate: u32,
    },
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

/// Repairs the pacer released, waiting for the interceptor chain.
type ReleasedRepairs = Arc<Mutex<VecDeque<rtc::rtp::Packet>>>;

/// Packets that waited at a busy permission gate and are now on their way to
/// the socket, by SSRC and sequence number.
type LateWrites = Arc<Mutex<HashMap<(u32, u16), LateWrite>>>;

const MAX_LATE_WRITES: usize = 1024;

pub(crate) struct LateWrite {
    stream: std::sync::Weak<MediaEgressStream>,
    /// Failures in a row before the guard counted the packet as sent.
    earlier: u32,
    voice: bool,
}

/// Coalescing ticket of a queued repair. The egress guard looks up the real
/// ticket; the pacer only needs a non-zero one to spot duplicates.
const QUEUED_REPAIR_CSRC: [u32; 2] = [0, 1];

/// Sends the NACK responder's RTX packets through the peer's [`MediaPacer`]
/// (`media_feedback.go:AddStream`, `media_pacer_repair.go`). They re-enter the
/// chain here, so numbering and the egress guard see them when they really leave.
///
/// shortcut: a retransmission without a negotiated RTX stream is not paced,
/// because it is indistinguishable from the original in the pacer; add a kind
/// to the queue if a client without RTX appears.
struct RepairPacer {
    pacer: Arc<MediaPacer>,
    released: ReleasedRepairs,
    rtx_to_primary: HashMap<u32, u32>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl RepairPacer {
    fn new(pacer: Arc<MediaPacer>, released: ReleasedRepairs) -> Self {
        Self {
            pacer,
            released,
            rtx_to_primary: HashMap::new(),
            read: VecDeque::new(),
            write: VecDeque::new(),
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for RepairPacer {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        if msg.message.has(&Attribute::Retransmission)
            && let Packet::Rtp(ref packet) = msg.message.packet
            && let Some(&primary) = self.rtx_to_primary.get(&packet.header.ssrc)
            // Tracks outside the router have no paced stream.
            && self.pacer.video_stream_ready(primary)
        {
            let mut header = from_rtc_rtp(packet).header;
            header.csrc = QUEUED_REPAIR_CSRC.to_vec();
            // A full queue drops the repair, as it drops new media.
            let _ = self.pacer.write(&header, &packet.payload);
            return Ok(());
        }
        self.write.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        if let Some(msg) = self.write.pop_front() {
            return Some(msg);
        }
        let mut released = self.released.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(packet) = released.pop_front() {
            // A repair of a sender that is gone would no longer meet its guard.
            if self.rtx_to_primary.contains_key(&packet.header.ssrc) {
                return Some(TaggedPacket {
                    now: Instant::now(),
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(Packet::Rtp(packet))
                        .with(Attribute::Retransmission),
                });
            }
        }
        None
    }

    fn handle_timeout(&mut self, _now: Instant) -> Result<(), RtcError> {
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        None
    }
}

impl Interceptor for RepairPacer {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        let rtx = info.ssrc_rtx.unwrap_or(0);
        self.rtx_to_primary
            .retain(|&bound, primary| *primary != info.ssrc || bound == rtx);
        if rtx != 0 {
            self.rtx_to_primary.insert(rtx, info.ssrc);
        }
        self.pacer
            .bind_negotiated(info.ssrc, rtx, twcc_extension_id(info).is_some());
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.rtx_to_primary
            .retain(|_, primary| *primary != info.ssrc);
        self.pacer.unbind_negotiated(info.ssrc);
    }

    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

fn twcc_extension_id(info: &StreamInfo) -> Option<u8> {
    info.rtp_header_extensions
        .iter()
        .find(|e| e.uri == TRANSPORT_CC_URI)
        .and_then(|e| u8::try_from(e.id).ok())
        .filter(|&id| id != 0)
}

/// Keeps the NACK generator from asking again for packets that RTX already
/// delivered: the generator only sees the RTX stream's own numbers
/// (`media_nack_receipt.go`).
#[derive(Default)]
struct RepairReceipts {
    filter: RepairNackFilter,
    streams: HashMap<u32, ReceiptStream>,
    rtx_to_primary: HashMap<u32, u32>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

struct ReceiptStream {
    token: RepairReceiptToken,
    seen: Option<RepairReceiptToken>,
}

impl RepairReceipts {
    fn observe(&mut self, packet: &rtc::rtp::Packet) {
        let mut header = RtpHeader {
            ssrc: packet.header.ssrc,
            sequence_number: packet.header.sequence_number,
            ..RtpHeader::default()
        };
        let mut rtx_ssrc = 0;
        if let Some(&primary) = self.rtx_to_primary.get(&packet.header.ssrc) {
            // Two bytes of original sequence number, then the media.
            let [high, low, _, ..] = packet.payload[..] else {
                return;
            };
            rtx_ssrc = packet.header.ssrc;
            header.ssrc = primary;
            header.sequence_number = u16::from_be_bytes([high, low]);
        }
        let Some(stream) = self.streams.get_mut(&header.ssrc) else {
            return;
        };
        let token = stream.token.clone();
        observe_repair_receipt(
            &mut stream.seen,
            &RtpPacket {
                header,
                payload: Vec::new(),
                padding_size: 0,
            },
            (rtx_ssrc == 0).then_some(&token),
            rtx_ssrc,
        );
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for RepairReceipts {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        if let Packet::Rtp(ref packet) = msg.message.packet {
            self.observe(packet);
        }
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, mut msg: TaggedPacket) -> Result<(), RtcError> {
        if let Packet::Rtcp(ref mut packets) = msg.message.packet {
            packets.retain_mut(|packet| {
                let Some(nack) = packet.as_any().downcast_ref::<RtcTransportLayerNack>() else {
                    return true;
                };
                let asked = TransportLayerNack {
                    sender_ssrc: nack.sender_ssrc,
                    media_ssrc: nack.media_ssrc,
                    nacks: nack
                        .nacks
                        .iter()
                        .map(|pair| NackPair {
                            packet_id: pair.packet_id,
                            lost_packets: pair.lost_packets,
                        })
                        .collect(),
                };
                let Some(wanted) = self.filter.filter_nack(&asked) else {
                    return false;
                };
                *packet = Box::new(rtc_nack(&wanted));
                true
            });
            if packets.is_empty() {
                return Ok(());
            }
        }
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

impl Interceptor for RepairReceipts {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        // An RTX stream is also bound on its own; it carries no media to track.
        if self.rtx_to_primary.contains_key(&info.ssrc) {
            return;
        }
        let Some(token) = self.filter.bind_remote_stream(info.ssrc, &info.mime_type) else {
            return;
        };
        self.streams
            .insert(info.ssrc, ReceiptStream { token, seen: None });
        if let Some(rtx) = info.ssrc_rtx {
            self.rtx_to_primary.insert(rtx, info.ssrc);
        }
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.filter.unbind_remote_stream(info.ssrc);
        self.streams.remove(&info.ssrc);
        self.rtx_to_primary
            .retain(|rtx, primary| *rtx != info.ssrc && *primary != info.ssrc);
    }
}

/// Asks senders for missing packets. rtc's own generator searches its whole
/// log per missing packet, so it cannot have this window (`nackgen`).
struct BoundedNacks {
    generator: Generator,
    sender_ssrc: u32,
    streams: HashSet<u32>,
    next: Option<Instant>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl BoundedNacks {
    fn new() -> Self {
        let mut ssrc = [0u8; 4];
        let _ = getrandom::fill(&mut ssrc);
        Self {
            // `engine_video_runtime.go`: 26 requests cover the reorder wait.
            generator: Generator::new(NackConfig {
                size: 16_384,
                max_nacks_per_packet: 26,
                ..NackConfig::default()
            })
            .expect("16384 is a valid log size"),
            sender_ssrc: u32::from_ne_bytes(ssrc),
            streams: HashSet::new(),
            next: None,
            read: VecDeque::new(),
            write: VecDeque::new(),
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for BoundedNacks {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        if let Packet::Rtp(ref packet) = msg.message.packet
            && self.streams.contains(&packet.header.ssrc)
        {
            self.generator
                .record_seq(packet.header.ssrc, packet.header.sequence_number);
            self.next.get_or_insert(msg.now + self.generator.interval());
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

    fn handle_timeout(&mut self, now: Instant) -> Result<(), RtcError> {
        if self.next.is_none_or(|at| at > now) {
            return Ok(());
        }
        self.next = Some(now + self.generator.interval());
        for nack in self.generator.collect(self.sender_ssrc) {
            self.write.push_back(TaggedPacket {
                now,
                transport: TransportContext::default(),
                message: AttributedPacket::new(Packet::Rtcp(vec![Box::new(rtc_nack(&nack))])),
            });
        }
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.next
    }
}

impl Interceptor for BoundedNacks {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        let feedback: Vec<_> = info
            .rtcp_feedback
            .iter()
            .map(|f| RtcpFeedback {
                feedback_type: f.typ.clone(),
                parameter: f.parameter.clone(),
            })
            .collect();
        if !stream_supports_nack(&feedback) {
            self.unbind_remote_stream(info);
        } else if self.streams.insert(info.ssrc) {
            self.generator.bind_remote_stream(info.ssrc, &feedback);
        }
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.streams.remove(&info.ssrc);
        self.generator.unbind_remote_stream(info.ssrc);
    }
}

fn rtc_nack(nack: &TransportLayerNack) -> RtcTransportLayerNack {
    RtcTransportLayerNack {
        sender_ssrc: nack.sender_ssrc,
        media_ssrc: nack.media_ssrc,
        nacks: nack
            .nacks
            .iter()
            .map(|pair| RtcNackPair {
                packet_id: pair.packet_id,
                lost_packets: pair.lost_packets,
            })
            .collect(),
    }
}

type SeqTicketEntry = (HashMap<u16, (u32, u32)>, VecDeque<u16>);

/// Wire-most interceptor (`Slot::from(500)`, below `NackResponder` and
/// `TwccSender`) enforcing [`MediaEgressStream`] tickets on primary AND
/// NACK/RTX retransmissions, feeding [`SendSideBwe`] on outbound sends &
/// inbound TWCC feedback, and recording SR/RR timing into [`EgressTiming`].
struct EgressGuardInterceptor {
    peer_instance_id: u64,
    egress: Option<Arc<MediaEgressRegistry>>,
    bwe: Arc<SendSideBwe>,
    pacer: Arc<MediaPacer>,
    rtx_to_primary: HashMap<u32, u32>,
    twcc_ext_by_ssrc: HashMap<u32, u8>,
    /// Packets numbered for transport-wide feedback so far.
    twcc_sent: u64,
    seq_tickets: HashMap<u32, SeqTicketEntry>,
    /// Packets whose permission gate was locked, with the time they are dropped.
    held: VecDeque<(Instant, TaggedPacket)>,
    next_held_try: Option<Instant>,
    late: LateWrites,
    audio_ssrcs: HashSet<u32>,
    clock_rates: HashMap<u32, u32>,
    upstream: Arc<UpstreamFeedback>,
    /// Extension that carries the transport-wide number, by received stream.
    received_twcc_ext: HashMap<u32, u8>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl EgressGuardInterceptor {
    fn new(
        peer_instance_id: u64,
        egress: Option<Arc<MediaEgressRegistry>>,
        bwe: Arc<SendSideBwe>,
        pacer: Arc<MediaPacer>,
        late: LateWrites,
        upstream: Arc<UpstreamFeedback>,
    ) -> Self {
        Self {
            peer_instance_id,
            egress,
            bwe,
            pacer,
            rtx_to_primary: HashMap::new(),
            twcc_ext_by_ssrc: HashMap::new(),
            twcc_sent: 0,
            seq_tickets: HashMap::new(),
            held: VecDeque::new(),
            next_held_try: None,
            late,
            audio_ssrcs: HashSet::new(),
            clock_rates: HashMap::new(),
            upstream,
            received_twcc_ext: HashMap::new(),
            read: VecDeque::new(),
            write: VecDeque::new(),
        }
    }

    fn binding_id(&self, ssrc: u32) -> String {
        format!("{}:{ssrc}", self.peer_instance_id)
    }

    fn record_seq_ticket(&mut self, ssrc: u32, seq: u16, ticket_words: (u32, u32)) {
        let (map, order) = self.seq_tickets.entry(ssrc).or_default();
        if map.insert(seq, ticket_words).is_none() {
            order.push_back(seq);
            while order.len() > MAX_RTX_TICKET_MAP_PER_SSRC {
                if let Some(old) = order.pop_front() {
                    map.remove(&old);
                }
            }
        }
    }

    fn lookup_seq_ticket(&self, ssrc: u32, seq: u16) -> Option<(u32, u32)> {
        self.seq_tickets.get(&ssrc)?.0.get(&seq).copied()
    }
}

fn from_rtc_sender_report(sr: &RtcSenderReport) -> SenderReport {
    SenderReport {
        ssrc: sr.ssrc,
        ntp_time: sr.ntp_time,
        rtp_time: sr.rtp_time,
        packet_count: sr.packet_count,
        octet_count: sr.octet_count,
    }
}

fn convert_twcc(fb: &RtcTransportLayerCc) -> noxa_cc::TransportLayerCc {
    let packet_chunks = fb
        .packet_chunks
        .iter()
        .map(|chunk| match chunk {
            RtcTwccChunk::RunLengthChunk(c) => noxa_cc::PacketStatusChunk::RunLength {
                packet_status_symbol: c.packet_status_symbol as u16,
                run_length: c.run_length,
            },
            RtcTwccChunk::StatusVectorChunk(c) => noxa_cc::PacketStatusChunk::StatusVector {
                symbol_list: c.symbol_list.iter().map(|s| *s as u16).collect(),
            },
        })
        .collect();
    let recv_deltas =
        fb.recv_deltas
            .iter()
            .map(|d| match d.type_tcc_packet {
                SymbolTypeTcc::PacketReceivedSmallDelta
                | SymbolTypeTcc::PacketReceivedLargeDelta => Some(d.delta),
                _ => None,
            })
            .collect();
    noxa_cc::TransportLayerCc {
        base_sequence_number: fb.base_sequence_number,
        packet_status_count: fb.packet_status_count,
        reference_time: fb.reference_time,
        packet_chunks,
        recv_deltas,
    }
}

/// The report as a timing capture keeps it.
fn timing_twcc(fb: &RtcTransportLayerCc) -> TwccFeedback {
    TwccFeedback {
        sender_ssrc: fb.sender_ssrc,
        media_ssrc: fb.media_ssrc,
        base_sequence_number: fb.base_sequence_number,
        packet_status_count: fb.packet_status_count,
        reference_time: fb.reference_time,
        fb_pkt_count: fb.fb_pkt_count,
        packet_chunks: fb
            .packet_chunks
            .iter()
            .map(|chunk| match chunk {
                RtcTwccChunk::RunLengthChunk(c) => TwccChunk::RunLength {
                    chunk_type: 0,
                    packet_status_symbol: c.packet_status_symbol as u16,
                    run_length: c.run_length,
                },
                RtcTwccChunk::StatusVectorChunk(c) => TwccChunk::StatusVector {
                    chunk_type: 1,
                    symbol_size: c.symbol_size as u16,
                    symbol_list: c.symbol_list.iter().map(|s| *s as u16).collect(),
                },
            })
            .collect(),
        recv_deltas: fb
            .recv_deltas
            .iter()
            .map(|d| {
                Some(TwccRecvDelta {
                    kind: d.type_tcc_packet as u16,
                    delta_us: d.delta,
                })
            })
            .collect(),
    }
}

fn to_cc_header(h: &rtc::rtp::header::Header) -> noxa_cc::Header {
    noxa_cc::Header {
        sequence_number: h.sequence_number,
        ssrc: h.ssrc,
        csrc: h.csrc.clone(),
        extension: h.extension,
        extension_profile: h.extension_profile,
        extensions: h
            .extensions
            .iter()
            .map(|e| (e.id, e.payload.to_vec()))
            .collect(),
        padding_size: 0,
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for EgressGuardInterceptor {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        if let Packet::Rtp(ref packet) = msg.message.packet {
            self.upstream
                .received(&packet.header, &self.received_twcc_ext, now_time());
        } else if let Packet::Rtcp(ref pkts) = msg.message.packet {
            let now = now_time();
            for pkt in pkts {
                if let Some(twcc) = pkt.as_any().downcast_ref::<RtcTransportLayerCc>() {
                    // Padding and evicted history are not evidence of loss.
                    if let Some(feedback) =
                        bounded_transport_feedback(&convert_twcc(twcc), self.twcc_sent)
                    {
                        let _ = self
                            .bwe
                            .write_rtcp(&[GccRtcpPacket::TransportLayerCc(feedback)]);
                        self.pacer.record_video_feedback(now);
                    }
                } else if let Some(rr) = pkt.as_any().downcast_ref::<RtcReceiverReport>() {
                    if let Some(ref reg) = self.egress {
                        for r in &rr.reports {
                            if let Some(stream) = reg.stream(&self.binding_id(r.ssrc)) {
                                stream.timing().observe_reception(
                                    &ReceptionReport {
                                        ssrc: r.ssrc,
                                        fraction_lost: r.fraction_lost,
                                        total_lost: r.total_lost,
                                        jitter: r.jitter,
                                        last_sender_report: r.last_sender_report,
                                        delay: r.delay,
                                    },
                                    now,
                                );
                            }
                        }
                    }
                } else if let Some(sr) = pkt.as_any().downcast_ref::<RtcSenderReport>()
                    && let Some(ref reg) = self.egress
                {
                    for r in &sr.reports {
                        if let Some(stream) = reg.stream(&self.binding_id(r.ssrc)) {
                            stream.timing().observe_reception(
                                &ReceptionReport {
                                    ssrc: r.ssrc,
                                    fraction_lost: r.fraction_lost,
                                    total_lost: r.total_lost,
                                    jitter: r.jitter,
                                    last_sender_report: r.last_sender_report,
                                    delay: r.delay,
                                },
                                now,
                            );
                        }
                    }
                }
            }
        }
        self.read.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        let ssrc = rtp_ssrc(&msg);
        // A packet must not overtake one of its stream that still waits.
        let busy = if ssrc.is_some() && self.held.iter().any(|(_, m)| rtp_ssrc(m) == ssrc) {
            Some(msg)
        } else {
            self.send(msg)
        };
        if let Some(msg) = busy
            && self.held.len() < BUSY_GATE_PACKETS
        {
            let now = Instant::now();
            self.held.push_back((now + BUSY_GATE_WAIT, msg));
            self.next_held_try.get_or_insert(now + BUSY_GATE_RETRY);
        }
        Ok(())
    }

    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write.pop_front()
    }

    fn handle_timeout(&mut self, now: Instant) -> Result<(), RtcError> {
        if self.next_held_try.is_none_or(|at| at > now) {
            return Ok(());
        }
        let mut blocked = HashSet::new();
        for (expires, msg) in std::mem::take(&mut self.held) {
            if now >= expires {
                continue;
            }
            let ssrc = rtp_ssrc(&msg);
            let busy = if blocked.contains(&ssrc) {
                Some(msg)
            } else {
                self.send_late(msg)
            };
            if let Some(msg) = busy {
                blocked.insert(ssrc);
                self.held.push_back((expires, msg));
            }
        }
        self.next_held_try = (!self.held.is_empty()).then(|| now + BUSY_GATE_RETRY);
        Ok(())
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.next_held_try
    }
}

fn rtp_ssrc(msg: &TaggedPacket) -> Option<u32> {
    match msg.message.packet {
        Packet::Rtp(ref packet) => Some(packet.header.ssrc),
        _ => None,
    }
}

impl EgressGuardInterceptor {
    /// Sends a packet that waited. Its writer is gone, so the stream is noted
    /// for [`PeerInner::send_datagrams`], which sees the result of the socket.
    fn send_late(&mut self, msg: TaggedPacket) -> Option<TaggedPacket> {
        let Packet::Rtp(packet) = &msg.message.packet else {
            return self.send(msg);
        };
        let (ssrc, sequence_number) = (packet.header.ssrc, packet.header.sequence_number);
        let primary = self.rtx_to_primary.get(&ssrc).copied().unwrap_or(ssrc);
        let stream = self
            .egress
            .as_ref()
            .and_then(|reg| reg.stream(&self.binding_id(primary)));
        let earlier = stream.as_ref().map_or(0, |s| s.failures());
        let queued = self.write.len();
        let busy = self.send(msg);
        if let Some(stream) = stream
            && self.write.len() > queued
        {
            let mut late = self.late.lock().unwrap_or_else(|e| e.into_inner());
            if late.len() >= MAX_LATE_WRITES {
                // Only packets that never reached the socket stay this long.
                late.clear();
            }
            late.insert(
                (ssrc, sequence_number),
                LateWrite {
                    stream: Arc::downgrade(&stream),
                    earlier,
                    voice: self.audio_ssrcs.contains(&ssrc),
                },
            );
        }
        busy
    }

    /// Checks and sends one packet. Returns it when only a locked permission
    /// gate stopped it.
    fn send(&mut self, mut msg: TaggedPacket) -> Option<TaggedPacket> {
        let is_retransmit = msg.message.has(&Attribute::Retransmission);
        match msg.message.packet {
            Packet::Rtp(ref mut rtc_pkt) => {
                let ssrc = rtc_pkt.header.ssrc;
                let rtx_primary = self.rtx_to_primary.get(&ssrc).copied();
                let primary_ssrc = rtx_primary.unwrap_or(ssrc);
                let lookup = self
                    .egress
                    .as_ref()
                    .map(|reg| reg.lookup(&self.binding_id(primary_ssrc)));

                match lookup {
                    Some(EgressLookup::Retired) => {
                        // Managed egress stream was retired while transport
                        // sender removal is still pending: fail closed so no
                        // cached NACK/RTX retransmission can leak.
                        return None;
                    }
                    Some(EgressLookup::Active(stream)) => {
                        let kind = if rtc_pkt.header.padding && rtc_pkt.payload.is_empty() {
                            MediaPacketKind::Padding
                        } else if rtx_primary.is_some() || is_retransmit {
                            MediaPacketKind::Rtx
                        } else {
                            MediaPacketKind::Primary
                        };

                        let mut crate_hdr = from_rtc_rtp(rtc_pkt).header;
                        if kind == MediaPacketKind::Primary && crate_hdr.csrc.len() == 2 {
                            self.record_seq_ticket(
                                primary_ssrc,
                                crate_hdr.sequence_number,
                                (crate_hdr.csrc[0], crate_hdr.csrc[1]),
                            );
                        } else if rtx_primary.is_some() && rtc_pkt.payload.len() >= 2 {
                            let orig_seq =
                                u16::from_be_bytes([rtc_pkt.payload[0], rtc_pkt.payload[1]]);
                            if let Some((hi, lo)) = self.lookup_seq_ticket(primary_ssrc, orig_seq) {
                                crate_hdr.csrc = vec![hi, lo];
                            }
                        } else if is_retransmit
                            && crate_hdr.csrc.len() != 2
                            && let Some((hi, lo)) =
                                self.lookup_seq_ticket(primary_ssrc, crate_hdr.sequence_number)
                        {
                            crate_hdr.csrc = vec![hi, lo];
                        }

                        let mut allowed = false;
                        let mut restored_csrc: Vec<u32> = Vec::new();
                        let payload_bytes = rtc_pkt.payload.to_vec();
                        let result = stream.write_result_kind_with_clock(
                            &crate_hdr,
                            &payload_bytes,
                            kind,
                            &now_time,
                            |restored, payload| {
                                allowed = true;
                                restored_csrc = restored.csrc.clone();
                                Ok(restored.marshal_size() + payload.len())
                            },
                        );
                        if !allowed {
                            return matches!(
                                result.reason,
                                MediaTerminalDropReason::ScopeBusy
                                    | MediaTerminalDropReason::PolicyBusy
                            )
                            .then_some(msg);
                        }
                        // Strip internal ticket CSRCs before SRTP encryption.
                        rtc_pkt.header.csrc = if rtx_primary.is_some() {
                            Vec::new()
                        } else {
                            restored_csrc
                        };
                    }
                    Some(EgressLookup::Unmanaged) | None => {}
                }

                let twcc_id = self.twcc_ext_by_ssrc.get(&ssrc).copied();
                if let Some(id) = twcc_id {
                    // Number only what really leaves: a packet refused above
                    // must not look like loss, and repairs count as traffic.
                    let sequence = (self.twcc_sent & 0xffff) as u16;
                    if rtc_pkt
                        .header
                        .set_extension(id, Bytes::copy_from_slice(&sequence.to_be_bytes()))
                        .is_ok()
                    {
                        self.twcc_sent += 1;
                    }
                    let cc_hdr = to_cc_header(&rtc_pkt.header);
                    let _ = self.bwe.on_sent(
                        now_time(),
                        &cc_hdr,
                        rtc_pkt.payload.len() as i64,
                        twcc_id,
                    );
                }
                self.write.push_back(msg);
            }
            Packet::Rtcp(ref mut pkts) => {
                let feedback: Vec<TwccFeedback> = pkts
                    .iter()
                    .filter_map(|pkt| pkt.as_any().downcast_ref::<RtcTransportLayerCc>())
                    .map(timing_twcc)
                    .collect();
                if !feedback.is_empty() {
                    self.upstream.begin(&feedback, now_time());
                }
                // The library reports on the clock of this server. A stream of
                // the router reports on the clock of the person it carries.
                if let Some(ref reg) = self.egress {
                    let now = now_time();
                    pkts.retain_mut(|pkt| {
                        let Some(sr) = pkt.as_any().downcast_ref::<RtcSenderReport>() else {
                            return true;
                        };
                        let Some(stream) = reg.stream(&self.binding_id(sr.ssrc)) else {
                            return true;
                        };
                        let clock_rate = self.clock_rates.get(&sr.ssrc).copied().unwrap_or(0);
                        let Some(report) = stream.sender_report(clock_rate, now) else {
                            return false;
                        };
                        *pkt = Box::new(RtcSenderReport {
                            ntp_time: report.ntp_time,
                            rtp_time: report.rtp_time,
                            packet_count: report.packet_count,
                            octet_count: report.octet_count,
                            ..sr.clone()
                        });
                        true
                    });
                    if pkts.is_empty() {
                        return None;
                    }
                }
                self.write.push_back(msg);
            }
            _ => {
                self.write.push_back(msg);
            }
        }
        None
    }
}

impl Interceptor for EgressGuardInterceptor {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        self.clock_rates.insert(info.ssrc, info.clock_rate);
        if info.mime_type.to_ascii_lowercase().starts_with("audio/") {
            // Voice is sparse and not paced: it says nothing about the capacity
            // for video, so it carries no transport-wide sequence either.
            self.audio_ssrcs.insert(info.ssrc);
        } else if let Some(id) = twcc_extension_id(info) {
            self.twcc_ext_by_ssrc.insert(info.ssrc, id);
            if let Some(rtx) = info.ssrc_rtx {
                self.twcc_ext_by_ssrc.insert(rtx, id);
            }
        }
        if let Some(rtx) = info.ssrc_rtx {
            self.rtx_to_primary.insert(rtx, info.ssrc);
        }
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.twcc_ext_by_ssrc.remove(&info.ssrc);
        self.audio_ssrcs.remove(&info.ssrc);
        self.clock_rates.remove(&info.ssrc);
        self.late
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|&(ssrc, _), _| ssrc != info.ssrc && Some(ssrc) != info.ssrc_rtx);
        self.seq_tickets.remove(&info.ssrc);
        self.held.retain(|(_, msg)| {
            let ssrc = rtp_ssrc(msg);
            ssrc != Some(info.ssrc) && (ssrc.is_none() || ssrc != info.ssrc_rtx)
        });
        if let Some(rtx) = info.ssrc_rtx {
            self.twcc_ext_by_ssrc.remove(&rtx);
            self.rtx_to_primary.remove(&rtx);
        }
        if let Some(ref reg) = self.egress {
            reg.release_retired(&self.binding_id(info.ssrc));
        }
    }

    fn bind_remote_stream(&mut self, info: &StreamInfo) {
        if let Some(id) = twcc_extension_id(info) {
            self.received_twcc_ext.insert(info.ssrc, id);
        }
    }

    fn unbind_remote_stream(&mut self, info: &StreamInfo) {
        self.received_twcc_ext.remove(&info.ssrc);
        self.upstream.unbound(info.ssrc, now_time());
    }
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
/// ICE servers, codec policy, egress guard, BWE, pacer, and `aws-lc-rs` crypto provider.
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_rtc_peer_connection(
    peer_instance_id: u64,
    certificate: RTCCertificate,
    ice_servers: Vec<RTCIceServer>,
    enable_av1: bool,
    bounds: VideoBounds,
    policy: MediaPolicy,
    egress: Option<Arc<MediaEgressRegistry>>,
    bwe: Arc<SendSideBwe>,
    pacer: Arc<MediaPacer>,
    released_repairs: ReleasedRepairs,
    late_writes: LateWrites,
    upstream: Arc<UpstreamFeedback>,
) -> Result<RTCPeerConnection, PeerError> {
    let mut media = MediaEngine::default();
    register_media_engine_codecs(&mut media, enable_av1, bounds, policy)?;

    let registry = Registry::new()
        .with(
            Slot::from(500),
            EgressGuardInterceptor::new(
                peer_instance_id,
                egress,
                bwe,
                Arc::clone(&pacer),
                late_writes,
                upstream,
            ),
        )
        .with(Slot::Pacer, RepairPacer::new(pacer, released_repairs))
        // Between the wire and the NACK generator on both legs.
        .with(Slot::from(6_500), RepairReceipts::default())
        .with(Slot::from(14_000), DeliverRtcp::default())
        .with(
            Slot::NackResponder,
            NackResponderBuilder::new()
                .with_size(VIDEO_RESEND_PACKETS)
                .build(),
        )
        .with(Slot::NackGenerator, BoundedNacks::new());
    for parameter in ["", "pli"] {
        media.register_feedback(
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: parameter.to_owned(),
            },
            RtpCodecKind::Video,
        );
    }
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
                // The list Pion offers; the rtc default adds a 32 bit tag.
                .with_srtp_protection_profiles(vec![
                    SrtpProtectionProfile::Srtp_Aead_Aes_256_Gcm,
                    SrtpProtectionProfile::Srtp_Aead_Aes_128_Gcm,
                    SrtpProtectionProfile::Srtp_Aes128_Cm_Hmac_Sha1_80,
                ])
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

    /// Blocks until the next RTP packet arrives or the track closes, returning
    /// the packet together with the codec snapshot captured at enqueue time.
    pub fn read_rtp_with_codec(&self) -> Option<(RtpPacket, RtpCodecParameters)> {
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = q.packets.pop_front() {
                return Some(item);
            }
            if q.closed {
                return None;
            }
            q = self.queue.1.wait(q).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Blocks until the next RTP packet arrives or the track closes.
    pub fn read_rtp(&self) -> Option<RtpPacket> {
        self.read_rtp_with_codec().map(|(pkt, _)| pkt)
    }

    /// Waits up to `timeout` for the next RTP packet and its stored codec
    /// snapshot. Returns `Ok(Some((pkt, codec)))`, `Ok(None)` on timeout, or
    /// `Err(PeerError)` when closed.
    pub fn read_rtp_timeout_with_codec(
        &self,
        timeout: Duration,
    ) -> Result<Option<(RtpPacket, RtpCodecParameters)>, PeerError> {
        let deadline = Instant::now() + timeout;
        let mut q = self.queue.0.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(item) = q.packets.pop_front() {
                return Ok(Some(item));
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

    /// Waits up to `timeout` for the next RTP packet. Returns `Ok(Some(pkt))`,
    /// `Ok(None)` on timeout, or `Err(PeerError)` when closed.
    pub fn read_rtp_timeout(&self, timeout: Duration) -> Result<Option<RtpPacket>, PeerError> {
        self.read_rtp_timeout_with_codec(timeout)
            .map(|opt| opt.map(|(pkt, _)| pkt))
    }
}

/// Outbound media track backed by an `rtc` [`RTCRtpSenderId`].
///
/// Implements [`TrackWriter`] for zero-copy SFU fanout and direct loopback sending.
pub struct LocalTrack {
    pub(crate) inner: Arc<PeerInner>,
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
        self.inner.send_datagrams(outbound)
    }
}

impl LocalTrack {
    /// Puts a repair packet the pacer released on the wire. The egress guard
    /// still checks its ticket.
    pub(crate) fn write_repair(&self, header: &RtpHeader, payload: &[u8]) -> Result<(), PeerError> {
        if self.closed.load(Ordering::Acquire) || self.inner.closed.load(Ordering::Acquire) {
            return Err(PeerError::Other("track closed".to_owned()));
        }
        let packet = rtc::rtp::Packet {
            header: rtc::rtp::header::Header {
                version: 2,
                marker: header.marker,
                payload_type: header.payload_type,
                sequence_number: header.sequence_number,
                timestamp: header.timestamp,
                ssrc: header.ssrc,
                ..Default::default()
            },
            payload: Bytes::copy_from_slice(payload),
        };
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            self.inner
                .released_repairs
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push_back(packet);
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound)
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
    upstream: Arc<UpstreamFeedback>,
    pc: RTCPeerConnection,
    signaling_state: SignalingState,
    connection_state: ConnectionState,
    local_ufrag: String,
    remote_ufrag: String,
    local_pwd: String,
    remote_pwd: String,
    local_sdp: Option<String>,
    remote_sdp: Option<String>,
    current_remote_sdp: Option<String>,
    local_candidates_added: bool,
    receivers: HashMap<RTCRtpReceiverId, ReceiverMeta>,
    receiver_by_track_rid: HashMap<(String, String), RTCRtpReceiverId>,
    receiver_by_ssrc: HashMap<u32, RTCRtpReceiverId>,
    all_tracks: Vec<Arc<RemoteTrack>>,
    sender_pt_cache: HashMap<(RTCRtpSenderId, String), Option<u8>>,
    own_transceivers: HashMap<RTCRtpTransceiverId, bool>,
    kinds: HashMap<String, bool>,
    client_sendonly: HashSet<String>,
    signaling_busy: bool,
    deferred_removals: Vec<RTCRtpSenderId>,
}

impl RtcPeerState {
    fn drain_writes(&mut self) -> Vec<OutboundDatagram> {
        let mut out = Vec::new();
        while let Some(msg) = self.pc.poll_write() {
            let id = is_bandwidth_feedback(&msg.message)
                .then(|| self.upstream.sending())
                .flatten();
            out.push((msg.message, msg.transport.peer_addr, id));
        }
        out
    }

    fn note_remote_sections(&mut self, sdp: &str) {
        self.client_sendonly.clear();
        let mut cur_kind: Option<bool> = None;
        let mut cur_mid: Option<String> = None;
        let mut cur_sendonly = false;
        let flush = |kinds: &mut HashMap<String, bool>,
                     sendonly_set: &mut HashSet<String>,
                     kind: Option<bool>,
                     mid: Option<String>,
                     sendonly: bool| {
            if let (Some(k), Some(m)) = (kind, mid) {
                kinds.insert(m.clone(), k);
                if sendonly {
                    sendonly_set.insert(m);
                }
            }
        };
        for raw in sdp.split(['\r', '\n']) {
            let line = raw.trim();
            if line.is_empty() {
                continue;
            }
            if let Some(rest) = line.strip_prefix("m=") {
                flush(
                    &mut self.kinds,
                    &mut self.client_sendonly,
                    cur_kind,
                    cur_mid.take(),
                    cur_sendonly,
                );
                cur_kind = Some(rest.starts_with("video"));
                cur_sendonly = false;
            } else if cur_kind.is_some() {
                if let Some(mid) = line.strip_prefix("a=mid:") {
                    cur_mid = Some(mid.trim().to_owned());
                } else if line == "a=sendonly" {
                    cur_sendonly = true;
                }
            }
        }
        flush(
            &mut self.kinds,
            &mut self.client_sendonly,
            cur_kind,
            cur_mid.take(),
            cur_sendonly,
        );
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

/// How long bandwidth feedback may wait before it says nothing useful.
const FEEDBACK_MAX_AGE: Duration = Duration::from_millis(250);

/// Bandwidth feedback on its way to [`spawn_feedback_writer`].
pub(crate) struct QueuedFeedback {
    data: BytesMut,
    to: SocketAddr,
    at: Instant,
    id: Option<u64>,
    upstream: Arc<UpstreamFeedback>,
}

/// Writes bandwidth feedback on its own thread, so that a slow write does not
/// hold up the thread that reads for every peer
/// (`upstream_twcc_dispatch.go:upstreamTWCCDispatch`). A full queue drops the
/// report; the next one follows within 100 ms. Ends with the last sender.
pub(crate) fn spawn_feedback_writer(socket: Arc<MediaUdpSocket>) -> SyncSender<QueuedFeedback> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<QueuedFeedback>(1024);
    thread::spawn(move || {
        for report in rx {
            let outcome = if report.at.elapsed() < FEEDBACK_MAX_AGE {
                feedback_outcome(&socket.send_to(&report.data, report.to))
            } else {
                FeedbackOutcome::Expired
            };
            report.upstream.end(report.id, outcome, now_time());
        }
    });
    tx
}

fn feedback_outcome(sent: &std::io::Result<usize>) -> FeedbackOutcome {
    match sent {
        Ok(n) => FeedbackOutcome::Written(*n),
        Err(_) => FeedbackOutcome::Failed,
    }
}

/// Whether an encrypted datagram starts with transport-wide feedback; SRTCP
/// leaves the first header readable.
/// A datagram with the identifier of its feedback write. It gets that under the
/// lock of the connection, because several threads send what they drained.
type OutboundDatagram = (BytesMut, SocketAddr, Option<u64>);

fn is_bandwidth_feedback(data: &[u8]) -> bool {
    data.len() > 8 && data[0] >> 6 == 2 && data[0] & 0x1f == 15 && data[1] == 205
}

pub(crate) struct PeerInner {
    pub(crate) peer_instance_id: u64,
    pub(crate) client_id: String,
    pc: Mutex<RtcPeerState>,
    signal_mu: Mutex<()>,
    socket: Arc<MediaUdpSocket>,
    owns_socket: bool,
    local_candidate_lines: Vec<String>,
    local_candidate_addrs: Vec<SocketAddr>,
    remote_policy: RemoteIcePolicy,
    video_bounds: Mutex<VideoBounds>,
    media_policy: MediaPolicy,
    egress: Option<Arc<MediaEgressRegistry>>,
    bwe: Arc<SendSideBwe>,
    pacer: Arc<MediaPacer>,
    released_repairs: ReleasedRepairs,
    late_writes: LateWrites,
    /// Set when one thread reads for several peers.
    pub(crate) feedback: OnceLock<SyncSender<QueuedFeedback>>,
    pub(crate) upstream: Arc<UpstreamFeedback>,
    video_recovery: Mutex<VideoReceiverRecoveryState>,
    candidates: Mutex<CandidateState>,
    callbacks: Mutex<PeerCallbacks>,
    /// When the router looks again at watches that have no picture yet.
    video_startup_at: Mutex<Option<Instant>>,
    rtt_tracker: VideoRepairRttTracker,
    ice_pair_responses: Mutex<HashMap<(String, String), (u64, f64)>>,
    layer_tracks: AtomicI32,
    closed: AtomicBool,
}

impl PeerInner {
    pub(crate) fn send_datagrams(&self, datagrams: Vec<OutboundDatagram>) -> Result<(), PeerError> {
        let mut first_err: Option<PeerError> = None;
        for (data, to, id) in datagrams {
            let feedback = is_bandwidth_feedback(&data);
            if !self.remote_policy.permits(to.ip()) {
                if feedback {
                    self.upstream.end(id, FeedbackOutcome::Failed, now_time());
                }
                continue;
            }
            if feedback && let Some(queue) = self.feedback.get() {
                let report = QueuedFeedback {
                    data,
                    to,
                    at: Instant::now(),
                    id,
                    upstream: Arc::clone(&self.upstream),
                };
                if queue.try_send(report).is_err() {
                    self.upstream
                        .end(id, FeedbackOutcome::QueueFull, now_time());
                }
                continue;
            }
            let sent = self.socket.send_to(&data, to);
            if feedback {
                self.upstream.end(id, feedback_outcome(&sent), now_time());
            }
            if self.settle_late_write(&data, &sent) {
                continue;
            }
            if let Err(e) = sent
                && first_err.is_none()
            {
                first_err = Some(PeerError::Send {
                    kind: e.kind(),
                    os_error: e.raw_os_error(),
                });
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Reports the socket result of a packet from [`LateWrites`] to its stream.
    /// Returns false for any other datagram.
    fn settle_late_write(&self, data: &[u8], sent: &std::io::Result<usize>) -> bool {
        // SRTP leaves the header readable; payload types 64 to 95 are RTCP.
        let [first, second, high, low, _, _, _, _, a, b, c, d, ..] = *data else {
            return false;
        };
        if first >> 6 != 2 || (64..96).contains(&(second & 0x7f)) {
            return false;
        }
        let ssrc = u32::from_be_bytes([a, b, c, d]);
        let Some(write) = self
            .late_writes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&(ssrc, u16::from_be_bytes([high, low])))
        else {
            return false;
        };
        if let Err(e) = sent
            && let Some(stream) = write.stream.upgrade()
        {
            let kind = crate::router::send_error_kind(e.kind(), e.raw_os_error());
            // Several packets may have waited; the one before may have failed too.
            let earlier = write.earlier.max(stream.failures());
            if stream.transport_failed(earlier, kind, write.voice, now_time()) {
                warn!(ssrc, error = %e,
                    "webrtc: media output write failed; backing off and retrying");
            }
        }
        true
    }

    fn send_datagrams_best_effort(&self, datagrams: Vec<OutboundDatagram>) {
        let _ = self.send_datagrams(datagrams);
    }

    fn resolve_local_addr_for(&self, from: SocketAddr) -> SocketAddr {
        let sock_local = self.socket.local_addr();
        if self.local_candidate_addrs.contains(&sock_local) {
            return sock_local;
        }
        if from.ip().is_loopback() {
            self.local_candidate_addrs
                .iter()
                .copied()
                .find(|a| a.ip().is_loopback())
                .or_else(|| self.local_candidate_addrs.first().copied())
                .unwrap_or(sock_local)
        } else {
            self.local_candidate_addrs
                .iter()
                .copied()
                .find(|a| !a.ip().is_loopback())
                .or_else(|| self.local_candidate_addrs.first().copied())
                .unwrap_or(sock_local)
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

    pub(crate) fn local_pwd(&self) -> String {
        self.pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_pwd
            .clone()
    }

    pub(crate) fn remote_pwd(&self) -> String {
        self.pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remote_pwd
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn set_connection_state_for_test(&self, state: ConnectionState) {
        self.pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connection_state = state;
    }

    pub(crate) fn handle_datagram(&self, data: &[u8], from: SocketAddr) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        if !self.remote_policy.permits(from.ip()) {
            return;
        }
        let local_addr = self.resolve_local_addr_for(from);
        {
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.pc.handle_read(TaggedBytesMut {
                now: Instant::now(),
                transport: TransportContext {
                    local_addr,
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
        let due = self
            .video_startup_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take_if(|at| *at <= now)
            .is_some();
        if due {
            let startup = self
                .callbacks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .video_startup
                .clone();
            if let Some(startup) = startup {
                startup();
            }
        }
    }

    pub(crate) fn pump_events_and_flush(&self) {
        let mut new_tracks: Vec<Arc<RemoteTrack>> = Vec::new();
        let mut state_changes: Vec<ConnectionState> = Vec::new();
        let mut rtcp_events: Vec<InboundRtcp> = Vec::new();
        let mut ice_candidates: Vec<LocalIceCandidate> = Vec::new();
        let outbound: Vec<OutboundDatagram>;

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
                            rid.clone(),
                            init.ssrc,
                            audio_level_ext_id,
                            initial_codec,
                        ));
                        st.receiver_by_ssrc.insert(init.ssrc, init.receiver_id);
                        if let Some(prev_id) = st
                            .receiver_by_track_rid
                            .insert((init.track_id.clone(), rid), init.receiver_id)
                            && prev_id != init.receiver_id
                            && let Some(prev) = st.receivers.remove(&prev_id)
                        {
                            prev.track.close();
                        }
                        if let Some(prev) = st.receivers.insert(
                            init.receiver_id,
                            ReceiverMeta {
                                receiver_id: init.receiver_id,
                                track: Arc::clone(&track),
                                codecs_by_pt,
                            },
                        ) {
                            prev.track.close();
                        }
                        st.all_tracks.push(Arc::clone(&track));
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
                        let recv_id_opt = st.receiver_by_ssrc.get(&ssrc).copied().or_else(|| {
                            st.receivers
                                .values()
                                .find(|m| m.track.id() == track_id)
                                .map(|m| m.receiver_id)
                        });
                        if let Some(recv_id) = recv_id_opt
                            && let Some(meta) = st.receivers.get(&recv_id)
                        {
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
                                    && let Some(m) = st.receivers.get_mut(&recv_id)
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
                            {
                                if let Some(track) = st
                                    .receivers
                                    .values()
                                    .map(|meta| &meta.track)
                                    .find(|track| track.ssrc() == sr.ssrc)
                                {
                                    rtcp_events.push(InboundRtcp::SenderReport {
                                        report: from_rtc_sender_report(sr),
                                        clock_rate: track.codec().capability.clock_rate,
                                    });
                                }
                                if sr.reports.is_empty() {
                                    continue;
                                }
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

        self.send_datagrams_best_effort(outbound);

        if !ice_candidates.is_empty() {
            let cb = {
                let mut c = self.candidates.lock().unwrap_or_else(|e| e.into_inner());
                for cand in &ice_candidates {
                    if c.local_emitted.len() >= MAX_LOCAL_EMITTED_CANDIDATES {
                        c.local_emitted.remove(0);
                    }
                    c.local_emitted.push(cand.clone());
                }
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
            for cand in &to_emit {
                if c.local_emitted.len() >= MAX_LOCAL_EMITTED_CANDIDATES {
                    c.local_emitted.remove(0);
                }
                c.local_emitted.push(cand.clone());
            }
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
            if !is_video || direction == RTCRtpTransceiverDirection::Sendonly {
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
        certificate: RTCCertificate,
        ice_servers: Vec<RTCIceServer>,
        enable_av1: bool,
        socket: Arc<MediaUdpSocket>,
        local_candidate_lines: Vec<String>,
        remote_policy: RemoteIcePolicy,
        video_bounds: VideoBounds,
        media_policy: MediaPolicy,
        egress: Option<Arc<MediaEgressRegistry>>,
        state_hook: Option<OnStateFn>,
        spawn_own_driver: bool,
    ) -> Result<Self, PeerError> {
        let peer_instance_id = NEXT_PEER_INSTANCE_ID.fetch_add(1, Ordering::Relaxed);
        let pacer = Arc::new(MediaPacer::new(None));
        let bwe = Arc::new(SendSideBwe::new(SendSideBweConfig {
            initial_bitrate: MEDIA_INITIAL_BITRATE,
            max_bitrate: 50_000_000,
            pacer: Some(Arc::new(NoOpPacer::new())),
            ..SendSideBweConfig::default()
        }));
        let weak_pacer = Arc::downgrade(&pacer);
        bwe.on_target_bitrate_change(move |rate| {
            if let Some(p) = weak_pacer.upgrade() {
                p.set_target_bitrate(rate);
            }
        });
        let weak_bwe = Arc::downgrade(&bwe);
        pacer.set_start_video_probe(Arc::new(move |demand| {
            weak_bwe
                .upgrade()
                .is_some_and(|bwe| bwe.start_video_probe(demand))
        }));
        let released_repairs = ReleasedRepairs::default();
        let late_writes = LateWrites::default();
        let upstream = Arc::new(UpstreamFeedback::new(now_time()));
        let pc = build_rtc_peer_connection(
            peer_instance_id,
            certificate,
            ice_servers,
            enable_av1,
            video_bounds,
            media_policy,
            egress.clone(),
            Arc::clone(&bwe),
            Arc::clone(&pacer),
            Arc::clone(&released_repairs),
            Arc::clone(&late_writes),
            Arc::clone(&upstream),
        )?;
        let sock_port = socket.local_addr().port();
        let local_candidate_addrs: Vec<SocketAddr> = local_candidate_lines
            .iter()
            .filter_map(|line| {
                let ip = candidate_ip(line)?;
                let port = line
                    .split_whitespace()
                    .nth(5)
                    .and_then(|p| p.parse::<u16>().ok())
                    .unwrap_or(sock_port);
                Some(SocketAddr::new(ip, port))
            })
            .collect();
        let inner = Arc::new(PeerInner {
            peer_instance_id,
            client_id,
            pc: Mutex::new(RtcPeerState {
                upstream: Arc::clone(&upstream),
                pc,
                signaling_state: SignalingState::Stable,
                connection_state: ConnectionState::New,
                local_ufrag: String::new(),
                remote_ufrag: String::new(),
                local_pwd: String::new(),
                remote_pwd: String::new(),
                local_sdp: None,
                remote_sdp: None,
                current_remote_sdp: None,
                local_candidates_added: false,
                receivers: HashMap::new(),
                receiver_by_track_rid: HashMap::new(),
                receiver_by_ssrc: HashMap::new(),
                all_tracks: Vec::new(),
                sender_pt_cache: HashMap::new(),
                own_transceivers: HashMap::new(),
                kinds: HashMap::new(),
                client_sendonly: HashSet::new(),
                signaling_busy: false,
                deferred_removals: Vec::new(),
            }),
            signal_mu: Mutex::new(()),
            socket,
            owns_socket: spawn_own_driver,
            local_candidate_lines,
            local_candidate_addrs,
            remote_policy,
            video_bounds: Mutex::new(video_bounds),
            media_policy,
            egress,
            bwe,
            pacer,
            released_repairs,
            late_writes,
            feedback: OnceLock::new(),
            upstream,
            video_recovery: Mutex::default(),
            candidates: Mutex::new(CandidateState::default()),
            callbacks: Mutex::new(PeerCallbacks {
                on_state: state_hook,
                ..PeerCallbacks::default()
            }),
            video_startup_at: Mutex::new(None),
            rtt_tracker: VideoRepairRttTracker::new(),
            ice_pair_responses: Mutex::new(HashMap::new()),
            layer_tracks: AtomicI32::new(0),
            closed: AtomicBool::new(false),
        });

        let driver = if spawn_own_driver {
            let worker_inner = Arc::clone(&inner);
            Some(thread::spawn(move || {
                let mut buf = [0u8; PEER_UDP_RECV_BUF_SIZE];
                let mut last_poll = Instant::now();
                while !worker_inner.closed.load(Ordering::Acquire) {
                    let datagram = worker_inner.socket.recv_from(&mut buf);
                    if let Ok((n, from)) = datagram {
                        worker_inner.handle_datagram(&buf[..n], from);
                    }
                    // Steady traffic must not starve the timers.
                    let now = Instant::now();
                    if datagram.is_err() || now.duration_since(last_poll) >= PEER_POLL_INTERVAL {
                        last_poll = now;
                        worker_inner.poll_timeout_and_pump(now);
                    }
                }
            }))
        } else {
            None
        };

        Ok(Self {
            inner,
            driver: Mutex::new(driver),
        })
    }

    pub fn client_id(&self) -> &str {
        &self.inner.client_id
    }

    /// Returns the peer-namespaced [`MediaEgressRegistry`] binding key for `ssrc`.
    pub fn egress_binding_id(&self, ssrc: u32) -> String {
        format!("{}:{ssrc}", self.inner.peer_instance_id)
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

    /// Accesses this peer's outbound media pacer.
    pub fn pacer(&self) -> &Arc<MediaPacer> {
        &self.inner.pacer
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

    /// Runs the video startup handler after `delay`, or earlier if it is
    /// already due before that.
    pub(crate) fn schedule_video_startup(&self, delay: Duration) {
        let at = Instant::now() + delay;
        let mut next = self
            .inner
            .video_startup_at
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *next = Some(next.map_or(at, |earlier| earlier.min(at)));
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

        let mut emit_host = false;
        let result = (|| -> Result<String, PeerError> {
            check_remote_sdp_budget(sdp)?;
            let candidates = description_candidates(sdp);
            let restart = offer_restarts_ice(sdp, &current_ufrag);
            if !restart {
                self.inner.admit_candidates(&candidates)?;
            }

            let filtered_sdp =
                filter_sdp_candidates(sdp, |ip| self.inner.remote_policy.permits(ip));
            let offer = RTCSessionDescription::offer(filtered_sdp)
                .map_err(|e| PeerError::Other(format!("setting remote offer: {e}")))?;

            let now = Instant::now();
            let answer_sdp = {
                let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
                st.pc
                    .set_remote_description(now, offer)
                    .map_err(|e| PeerError::Other(format!("setting remote offer: {e}")))?;
                st.note_remote_sections(sdp);
                let new_ufrag = extract_sdp_ufrag(sdp).unwrap_or_default();
                let restarted = restart && !new_ufrag.is_empty() && new_ufrag != current_ufrag;
                if restart {
                    let mut c = self
                        .inner
                        .candidates
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    if restarted {
                        c.seen.clear();
                        c.warned = false;
                        c.local_emitted.clear();
                    }
                    for cand in &candidates {
                        c.seen.insert(cand.clone());
                    }
                }
                if restarted {
                    st.local_candidates_added = false;
                }
                st.signaling_state = SignalingState::HaveRemoteOffer;
                st.remote_sdp = Some(sdp.to_owned());
                if !new_ufrag.is_empty() {
                    st.remote_ufrag = new_ufrag;
                }
                if let Some(pwd) = extract_sdp_pwd(sdp) {
                    st.remote_pwd = pwd;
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
                if let Some(pwd) = extract_sdp_pwd(&local_sdp) {
                    st.local_pwd = pwd;
                }
                st.local_sdp = Some(local_sdp.clone());
                st.current_remote_sdp = Some(sdp.to_owned());
                st.signaling_state = SignalingState::Stable;
                st.clear_codec_caches();
                local_sdp
            };

            Ok(answer_sdp)
        })();

        {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.signaling_busy = false;
            PeerInner::flush_deferred_removals_locked(&mut st);
        }

        // Release signal_mu before invoking callbacks or pumping events to avoid re-entrant deadlock.
        drop(_sig);
        if emit_host {
            self.inner.emit_local_host_candidates();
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

            let filtered_sdp =
                filter_sdp_candidates(sdp, |ip| self.inner.remote_policy.permits(ip));
            let answer = RTCSessionDescription::answer(filtered_sdp)
                .map_err(|e| PeerError::Other(format!("setting remote answer: {e}")))?;
            let now = Instant::now();
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.pc
                .set_remote_description(now, answer)
                .map_err(|e| PeerError::Other(format!("setting remote answer: {e}")))?;
            if let Some(ufrag) = extract_sdp_ufrag(sdp) {
                st.remote_ufrag = ufrag;
            }
            if let Some(pwd) = extract_sdp_pwd(sdp) {
                st.remote_pwd = pwd;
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

        drop(_sig);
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
            if let Some(pwd) = extract_sdp_pwd(&local_sdp) {
                st.local_pwd = pwd;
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

        drop(_sig);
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
        let ssrc = allocate_global_ssrc();
        let track = |codec: RTCRtpCodec| {
            MediaStreamTrack::new(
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
                    codec,
                    ..Default::default()
                }],
            )
        };
        let unnamed = track(RTCRtpCodec::default());
        let sender_id = if st.add_track_would_hit_client_sendonly(is_video) {
            st.pc
                .add_transceiver_from_track(unnamed, None)
                .map(RTCRtpSenderId::from)
        } else {
            st.pc.add_track(unnamed)
        }
        .map_err(|e| PeerError::Other(format!("adding track: {e}")))?;
        // `rtc` binds only streams with a codec to the interceptors, and without
        // that nothing answers NACKs. Naming it above would drop all other
        // codecs from the offer. The format line is left out so the payload type
        // is the one `resolve_sender_pt` picks.
        if let Some(mut sender) = st.pc.rtp_sender(sender_id) {
            sender
                .replace_track(track(RTCRtpCodec {
                    mime_type: codec.mime_type.clone(),
                    clock_rate: codec.clock_rate,
                    channels: codec.channels,
                    ..Default::default()
                }))
                .map_err(|e| PeerError::Other(format!("naming the track's codec: {e}")))?;
        }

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

    /// Excludes offer and answer handling while the guard lives.
    pub(crate) fn lock_signaling(&self) -> MutexGuard<'_, ()> {
        self.inner
            .signal_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Reports whether signaling completed for `sender_id` and it may send.
    pub(crate) fn sender_negotiated(&self, sender_id: RTCRtpSenderId) -> bool {
        let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
        st.pc.rtp_transceiver(sender_id.into()).is_some_and(|t| {
            t.sender().is_some()
                && t.mid().is_some()
                && matches!(
                    // What the viewer answered, not what this side would like.
                    t.current_direction(),
                    RTCRtpTransceiverDirection::Sendonly | RTCRtpTransceiverDirection::Sendrecv
                )
        })
    }

    pub(crate) fn transceiver_count(&self) -> usize {
        let st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
        st.pc.get_transceivers().count()
    }

    /// Receiver recovery budget of this connection; it outlives single watches.
    pub(crate) fn video_recovery(&self) -> &Mutex<VideoReceiverRecoveryState> {
        &self.inner.video_recovery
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
        self.inner.send_datagrams(outbound)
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
        self.inner.send_datagrams(outbound)
    }

    /// The network path ICE chose, for the operator
    /// (`stream_operator_route.go:readSelectedStreamRoute`). Never contains a
    /// password.
    pub(crate) fn selected_route(
        &self,
    ) -> Result<SelectedStreamRoute, StreamRouteUnavailableError> {
        let candidate = |c: &RTCIceCandidate| {
            validate_stream_route_candidate(
                c.component,
                &c.address,
                c.port,
                &c.protocol.to_string(),
                &c.typ.to_string(),
            )
            .ok_or(StreamRouteUnavailableError)
        };
        let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
        if st.connection_state != ConnectionState::Connected {
            return Err(StreamRouteUnavailableError);
        }
        let receiver = st
            .receivers
            .values()
            .next()
            .map(|meta| meta.receiver_id)
            .ok_or(StreamRouteUnavailableError)?;
        let receiver = st
            .pc
            .rtp_receiver(receiver)
            .ok_or(StreamRouteUnavailableError)?;
        let ice = receiver
            .transport()
            .ok_or(StreamRouteUnavailableError)?
            .ice_transport();
        let pair = ice
            .get_selected_candidate_pair()
            .ok_or(StreamRouteUnavailableError)?;
        let local = ice
            .get_local_parameters()
            .ok_or(StreamRouteUnavailableError)?;
        let remote = ice
            .get_remote_parameters()
            .ok_or(StreamRouteUnavailableError)?;
        Ok(SelectedStreamRoute {
            peer_id: format!("peer-{}", self.inner.peer_instance_id),
            local_ufrag: local.username_fragment,
            remote_ufrag: remote.username_fragment,
            local: candidate(pair.local())?,
            remote: candidate(pair.remote())?,
        })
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
            let mut resp_map = inner
                .ice_pair_responses
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for entry in report.iter() {
                if let RTCStatsReportEntry::IceCandidatePair(pair) = entry {
                    let key = (
                        pair.local_candidate_id.clone(),
                        pair.remote_candidate_id.clone(),
                    );
                    let last_response_ms = if pair.responses_received == 0 {
                        0.0
                    } else {
                        let entry = resp_map.entry(key).or_insert((0, 0.0));
                        if pair.responses_received > entry.0 {
                            entry.0 = pair.responses_received;
                            entry.1 = now_ms;
                        }
                        entry.1
                    };
                    let sample = IceCandidatePairSample {
                        local_candidate_id: pair.local_candidate_id.clone(),
                        remote_candidate_id: pair.remote_candidate_id.clone(),
                        succeeded: pair.state == RTCStatsIceCandidatePairState::Succeeded,
                        responses_received: pair.responses_received,
                        current_rtt_seconds: pair.current_round_trip_time,
                        last_response_ms,
                    };
                    if pair.nominated && sample.succeeded {
                        selected = Some(sample.clone());
                    }
                    samples.push(sample);
                }
            }
            drop(resp_map);
            let Some(sel) = selected else {
                return (0, noxa_gocompat_time::Time::default());
            };
            video_repair_rtt_from_stats(&sel, &sel, &samples, now)
        })
    }

    /// Closes the peer connection, clears retained callbacks, stops any
    /// per-peer driver thread, releases any owned UDP socket, and wakes all
    /// blocked remote track readers (`peer.go:Close`).
    pub fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Clear callbacks first to break any strong-reference cycles immediately.
        *self
            .inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = PeerCallbacks::default();
        self.inner
            .candidates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .on_local_candidate = None;

        self.inner.rtt_tracker.close();
        self.inner.pacer.close();
        self.inner.upstream.close(now_time());
        let _ = self.inner.bwe.close();
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.pc.close();
            st.signaling_state = SignalingState::Closed;
            st.connection_state = ConnectionState::Closed;
            for meta in st.receivers.values() {
                meta.track.close();
            }
            for track in &st.all_tracks {
                track.close();
            }
            st.drain_writes()
        };
        self.inner.send_datagrams_best_effort(outbound);
        if let Some(handle) = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
        if self.inner.owns_socket {
            self.inner.socket.close();
        }
        if let Some(ref reg) = self.inner.egress {
            reg.release_retired_prefix(&format!("{}:", self.inner.peer_instance_id));
        }
    }
}

impl Drop for PeerConnectionWrapper {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Engine, NetworkConfig};
    use crate::media_egress::{MediaDelivery, MediaTicket, ScopeCheckFn};
    use crate::media_pacer::PacedStreamConfig;
    use crate::rtp::{MIME_TYPE_VP8, SLOT_CAM};
    use rtc::rtcp::transport_feedbacks::transport_layer_nack::{NackPair, TransportLayerNack};

    struct VideoPair {
        srv_engine: Arc<Engine>,
        cli_engine: Arc<Engine>,
        srv_pc: Arc<PeerConnectionWrapper>,
        cli_pc: Arc<PeerConnectionWrapper>,
        video: Arc<LocalTrack>,
        egress: Arc<MediaEgressStream>,
        received: Arc<Mutex<Vec<RtpPacket>>>,
    }

    /// Connects a server and a client peer, delivers video packet 500 and
    /// loses packet 501.
    fn connected_video_pair() -> VideoPair {
        observed_video_pair(None, "127.0.0.1:0")
    }

    fn observed_video_pair(
        observer: Option<crate::media_socket::MediaSocketFaultFn>,
        udp_addr: &str,
    ) -> VideoPair {
        let srv_engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: udp_addr.to_owned(),
                allowed_remote_cidrs: vec!["127.0.0.0/8".to_owned()],
                ..NetworkConfig::default()
            },
        )
        .expect("srv engine");
        let cli_engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: udp_addr.to_owned(),
                allowed_remote_cidrs: vec!["127.0.0.0/8".to_owned()],
                ..NetworkConfig::default()
            },
        )
        .expect("cli engine");

        let srv_pc = srv_engine.new_peer_connection("srv").expect("srv pc");
        let cli_pc = cli_engine.new_peer_connection("cli").expect("cli pc");

        srv_pc.inner.socket.set_fault(observer.clone());
        cli_pc.inner.socket.set_fault(observer);

        let received = Arc::new(Mutex::new(Vec::<RtpPacket>::new()));
        let recv_clone = Arc::clone(&received);
        cli_pc.set_on_track(Arc::new(move |track: Arc<RemoteTrack>| {
            let dst = Arc::clone(&recv_clone);
            std::thread::spawn(move || {
                while let Some(pkt) = track.read_rtp() {
                    dst.lock().unwrap().push(pkt);
                }
            });
        }));

        let srv_video = srv_pc
            .add_track(
                "srv-stream",
                "srv-video",
                true,
                RtpCodecCapability {
                    mime_type: MIME_TYPE_VP8.to_owned(),
                    clock_rate: 90_000,
                    ..RtpCodecCapability::default()
                },
                true,
            )
            .expect("srv video track");
        let ssrc = srv_video.ssrc();
        let binding_id = srv_pc.egress_binding_id(ssrc);
        let reg = srv_pc.egress().expect("srv egress").clone();
        let egress = Arc::new(MediaEgressStream::new(Arc::clone(&reg)));
        egress.set_output_ssrc(ssrc);
        reg.bind(&binding_id, Arc::clone(&egress))
            .expect("bind egress");

        let offer = srv_pc.create_offer().expect("srv offer");
        let answer = cli_pc.handle_offer(&offer).expect("cli answer");
        srv_pc.handle_answer(&answer).expect("srv handle_answer");
        for c in srv_pc.local_candidates() {
            let _ =
                cli_pc.add_ice_candidate(&c.candidate, Some(&c.sdp_mid), Some(c.sdp_mline_index));
        }
        for c in cli_pc.local_candidates() {
            let _ =
                srv_pc.add_ice_candidate(&c.candidate, Some(&c.sdp_mid), Some(c.sdp_mline_index));
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline
            && (srv_pc.connection_state() != ConnectionState::Connected
                || cli_pc.connection_state() != ConnectionState::Connected)
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(srv_pc.connection_state(), ConnectionState::Connected);

        let now = now_time();
        let raw = RtpPacket {
            header: RtpHeader {
                version: 2,
                marker: true,
                payload_type: 96,
                sequence_number: 500,
                timestamp: 500 * 3000,
                ssrc,
                ..RtpHeader::default()
            },
            payload: vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xe0, 0x00],
            padding_size: 0,
        };
        let ticket = || MediaTicket {
            id: reg.ticket_id(),
            delivery: MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "bob".to_owned(),
                slot: SLOT_CAM.to_owned(),
                ..MediaDelivery::default()
            },
            ..MediaTicket::default()
        };
        let ticketed = egress.prepare(&raw, ticket(), now).expect("prepare ticket");
        srv_video
            .write_rtp_packet(&ticketed)
            .expect("write primary packet");
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && received.lock().unwrap().is_empty() {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(received.lock().unwrap().len(), 1);

        let mut lost = raw;
        lost.header.sequence_number = 501;
        let ticketed = egress.prepare(&lost, ticket(), now).expect("prepare");
        let socket = &srv_pc.inner.socket;
        socket.set_fault(Some(Arc::new(|_| Err(std::io::Error::other("lost")))));
        assert!(srv_video.write_rtp_packet(&ticketed).is_err());
        socket.set_fault(None);
        VideoPair {
            srv_engine,
            cli_engine,
            srv_pc,
            cli_pc,
            video: srv_video,
            egress,
            received,
        }
    }

    impl VideoPair {
        /// Sends a real RTCP NACK for packet 501 from client to server.
        fn nack_lost_packet(&self) {
            let (cli_pc, ssrc) = (&self.cli_pc, self.video.ssrc());
            let outbound = {
                let mut st = cli_pc.inner.pc.lock().unwrap();
                let recv_id = st
                    .receivers
                    .values()
                    .find(|m| m.track.is_video())
                    .map(|m| m.receiver_id)
                    .expect("client video receiver");
                let mut recv = st.pc.rtp_receiver(recv_id).expect("rtp_receiver");
                recv.write_rtcp(
                    Instant::now(),
                    vec![Box::new(TransportLayerNack {
                        sender_ssrc: 0,
                        media_ssrc: ssrc,
                        nacks: vec![NackPair {
                            packet_id: 501,
                            lost_packets: 0,
                        }],
                    })],
                )
                .expect("write NACK");
                st.drain_writes()
            };
            cli_pc
                .inner
                .send_datagrams(outbound)
                .expect("send NACK datagram");
        }

        fn video_packet(&self, sequence_number: u16) -> RtpPacket {
            RtpPacket {
                header: RtpHeader {
                    version: 2,
                    marker: true,
                    payload_type: 96,
                    sequence_number,
                    timestamp: u32::from(sequence_number) * 3000,
                    ssrc: self.video.ssrc(),
                    ..RtpHeader::default()
                },
                payload: vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xe0, 0x00],
                padding_size: 0,
            }
        }

        fn send(&self, sequence_number: u16, scope_check: Option<ScopeCheckFn>) {
            let ticket = MediaTicket {
                id: self.srv_pc.egress().unwrap().ticket_id(),
                delivery: MediaDelivery {
                    slot: SLOT_CAM.to_owned(),
                    ..MediaDelivery::default()
                },
                scope_check,
                ..MediaTicket::default()
            };
            let packet = self
                .egress
                .prepare(&self.video_packet(sequence_number), ticket, now_time())
                .expect("prepare");
            self.video.write_rtp_packet(&packet).expect("write");
        }

        fn wait_received(&self, sequence_number: u16) -> bool {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if self
                    .received
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|p| p.header.sequence_number == sequence_number)
                {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }

        fn close(&self) {
            self.cli_pc.close();
            self.srv_pc.close();
            self.cli_engine.close();
            self.srv_engine.close();
        }
    }

    #[test]
    fn nack_repairs_leave_through_the_pacer() {
        let pair = connected_video_pair();
        let ssrc = pair.video.ssrc();
        let repairs = Arc::new(Mutex::new(Vec::<RtpHeader>::new()));
        let (track, seen) = (Arc::clone(&pair.video), Arc::clone(&repairs));
        pair.srv_pc.pacer().add_stream(
            ssrc,
            PacedStreamConfig::default(),
            Arc::new(move |header, payload| {
                assert_ne!(header.ssrc, track.ssrc());
                seen.lock().unwrap().push(header.clone());
                track
                    .write_repair(header, payload)
                    .map(|()| payload.len())
                    .map_err(|_| crate::media_egress::WriteErrorKind::Other)
            }),
        );

        pair.nack_lost_packet();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && pair.received.lock().unwrap().len() < 2 {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(repairs.lock().unwrap().len(), 1, "repair skipped the pacer");
        let received = pair.received.lock().unwrap();
        assert_eq!(received.len(), 2, "repair did not reach the client");
        assert_eq!(received[1].header.sequence_number, 501);
        assert_eq!(received[1].payload, received[0].payload);
        drop(received);
        pair.close();
    }

    #[test]
    fn dtls_offers_no_short_srtp_authentication_tag() {
        // use_srtp extension of the ClientHello: GCM 256, GCM 128, SHA1_80.
        let wanted = [0, 14, 0, 9, 0, 6, 0, 8, 0, 7, 0, 1, 0];
        let offered = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&offered);
        observed_video_pair(
            Some(Arc::new(move |data: &[u8]| {
                if data.windows(wanted.len()).any(|w| w == wanted) {
                    seen.store(true, Ordering::Release);
                }
                Ok(())
            })),
            "127.0.0.1:0",
        )
        .close();
        assert!(offered.load(Ordering::Acquire));
    }

    #[test]
    fn a_briefly_locked_permission_gate_delays_a_packet_but_keeps_it_in_order() {
        let pair = connected_video_pair();
        let tries = Arc::new(AtomicU64::new(0));
        let seen = Arc::clone(&tries);
        pair.send(
            502,
            Some(Arc::new(move |_, _, commit| {
                let busy = seen.fetch_add(1, Ordering::AcqRel) < 2;
                if !busy {
                    commit();
                }
                busy
            })),
        );
        pair.send(503, None);
        assert!(pair.wait_received(503));
        let order: Vec<u16> = pair
            .received
            .lock()
            .unwrap()
            .iter()
            .map(|p| p.header.sequence_number)
            .collect();
        let at = |seq| order.iter().position(|&s| s == seq);
        assert!(at(502).is_some() && at(502) < at(503), "{order:?}");

        // A gate that stays locked loses the packet instead of blocking.
        pair.send(504, Some(Arc::new(|_, _, _| true)));
        std::thread::sleep(BUSY_GATE_WAIT * 2);
        pair.send(505, None);
        assert!(pair.wait_received(505));
        assert!(
            pair.received
                .lock()
                .unwrap()
                .iter()
                .all(|p| p.header.sequence_number != 504)
        );
        pair.close();
    }

    #[test]
    fn a_packet_that_waited_reports_a_refusing_socket() {
        let pair = connected_video_pair();
        let failures = |count| {
            let deadline = Instant::now() + Duration::from_secs(3);
            while pair.egress.failures() != count && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            pair.egress.failures() == count
        };
        for (sequence_number, count) in [(502, 1), (503, 2)] {
            let tries = AtomicU64::new(0);
            pair.srv_pc
                .inner
                .socket
                .set_fault(Some(Arc::new(|_| Err(std::io::Error::other("refused")))));
            pair.send(
                sequence_number,
                Some(Arc::new(move |_, _, commit| {
                    let busy = tries.fetch_add(1, Ordering::AcqRel) < 1;
                    if !busy {
                        commit();
                    }
                    busy
                })),
            );
            assert!(failures(count), "{count}: {}", pair.egress.failures());
            // The next packet has to wait until the output may be used again.
            pair.srv_pc.inner.socket.set_fault(None);
            std::thread::sleep(Duration::from_millis(1_100));
        }
        pair.send(504, None);
        assert!(pair.wait_received(504));
        assert!(failures(0));
        assert!(pair.srv_pc.inner.late_writes.lock().unwrap().is_empty());
        pair.close();
    }

    #[test]
    fn steady_traffic_does_not_starve_the_timers() {
        // Without an address each peer has its own socket and driver thread.
        let pair = observed_video_pair(None, "");
        let port = pair.cli_pc.inner.socket.local_addr().port();
        let to = SocketAddr::from(([127, 0, 0, 1], port));
        let stop = Arc::new(AtomicBool::new(false));
        // Several senders, so that one of them sleeping late leaves no pause.
        let flood: Vec<_> = (0..4)
            .map(|_| {
                let stopping = Arc::clone(&stop);
                std::thread::spawn(move || {
                    let noise = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
                    while !stopping.load(Ordering::Acquire) {
                        let _ = noise.send_to(&[0xff; 20], to);
                        std::thread::sleep(Duration::from_micros(500));
                    }
                })
            })
            .collect();
        std::thread::sleep(Duration::from_millis(50));
        // 501 is lost; the client asks for it when its timer runs.
        pair.send(502, None);
        assert!(pair.wait_received(501), "no NACK under steady traffic");
        stop.store(true, Ordering::Release);
        for thread in flood {
            thread.join().unwrap();
        }
        pair.close();
    }

    #[test]
    fn a_video_packet_can_be_resent_long_after_it_was_sent() {
        let pair = connected_video_pair();
        // The client must not ask by itself.
        pair.cli_pc
            .inner
            .socket
            .set_fault(Some(Arc::new(|_| Err(std::io::Error::other("muted")))));
        for seq in 502..502 + 3_000 {
            pair.send(seq, None);
        }
        pair.cli_pc.inner.socket.set_fault(None);
        pair.nack_lost_packet();
        assert!(pair.wait_received(501));
        pair.close();
    }

    #[test]
    fn missing_packets_are_requested_across_a_wide_window_but_not_forever() {
        let mut nacks = BoundedNacks::new();
        nacks.bind_remote_stream(&StreamInfo {
            ssrc: 11,
            rtcp_feedback: vec![rtc::interceptor::RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            }],
            ..StreamInfo::default()
        });
        let start = Instant::now();
        for sequence_number in (0..10_000u16).filter(|s| *s != 100) {
            let mut packet = rtc::rtp::Packet::default();
            packet.header.ssrc = 11;
            packet.header.sequence_number = sequence_number;
            nacks
                .handle_read(TaggedPacket {
                    now: start,
                    transport: TransportContext::default(),
                    message: AttributedPacket::new(Packet::Rtp(packet)),
                })
                .unwrap();
            assert!(nacks.poll_read().is_some());
        }
        let mut requests = 0;
        for tick in 1..=60 {
            nacks
                .handle_timeout(start + Duration::from_millis(100) * tick)
                .unwrap();
            while let Some(msg) = nacks.poll_write() {
                let Packet::Rtcp(packets) = msg.message.packet else {
                    panic!("not RTCP");
                };
                let nack = packets[0]
                    .as_any()
                    .downcast_ref::<TransportLayerNack>()
                    .unwrap();
                assert_eq!(nack.nacks[0].packet_id, 100);
                requests += 1;
            }
        }
        assert_eq!(requests, 26);
    }

    #[test]
    fn packets_repaired_by_rtx_are_not_requested_again() {
        let mut receipts = RepairReceipts::default();
        receipts.bind_remote_stream(&StreamInfo {
            ssrc: 11,
            ssrc_rtx: Some(22),
            mime_type: "video/VP8".to_owned(),
            ..StreamInfo::default()
        });
        let tagged = |packet| TaggedPacket {
            now: Instant::now(),
            transport: TransportContext::default(),
            message: AttributedPacket::new(packet),
        };
        for (ssrc, sequence_number, payload) in [
            (11, 100, &[1u8, 2, 3][..]),
            (11, 103, &[1, 2, 3]),
            (22, 7, &[0, 101, 9]),
        ] {
            let mut packet = rtc::rtp::Packet {
                payload: Bytes::copy_from_slice(payload),
                ..Default::default()
            };
            packet.header.ssrc = ssrc;
            packet.header.sequence_number = sequence_number;
            receipts.handle_read(tagged(Packet::Rtp(packet))).unwrap();
            assert!(receipts.poll_read().is_some());
        }
        let mut ask = |packet_id, lost_packets| {
            receipts
                .handle_write(tagged(Packet::Rtcp(vec![Box::new(TransportLayerNack {
                    sender_ssrc: 1,
                    media_ssrc: 11,
                    nacks: vec![NackPair {
                        packet_id,
                        lost_packets,
                    }],
                })])))
                .unwrap();
            receipts.poll_write().map(|msg| {
                let Packet::Rtcp(packets) = msg.message.packet else {
                    panic!("not RTCP");
                };
                packets[0]
                    .as_any()
                    .downcast_ref::<TransportLayerNack>()
                    .unwrap()
                    .nacks
                    .clone()
            })
        };
        assert!(ask(101, 0).is_none());
        assert_eq!(
            ask(101, 1),
            Some(vec![NackPair {
                packet_id: 102,
                lost_packets: 0
            }])
        );
    }

    #[test]
    fn retired_egress_drops_real_nack_retransmission_while_removal_deferred() {
        let pair = connected_video_pair();
        let VideoPair {
            srv_pc,
            video: srv_video,
            egress,
            received,
            ..
        } = &pair;
        let reg = srv_pc.egress().expect("srv egress").clone();
        let binding_id = srv_pc.egress_binding_id(srv_video.ssrc());

        // Keep a local offer outstanding so remove_sender() is deferred.
        let _reneg = srv_pc.create_offer().expect("outstanding offer");
        assert_eq!(srv_pc.signaling_state(), SignalingState::HaveLocalOffer);

        // Retire egress (simulating Router::stop_egress) and defer sender removal.
        egress.stop();
        reg.retire(&binding_id, egress);
        srv_pc.remove_sender(srv_video.sender_id());

        pair.nack_lost_packet();

        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(
            received.lock().unwrap().len(),
            1,
            "retired managed egress stream MUST drop NACK retransmissions while sender removal is deferred"
        );

        pair.close();
    }
}
