//! Live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`) + `noxa-mediacc-gcc`
//! implementation of [`crate::PeerTransport`] for publish-only native H.264
//! screen video and optional Opus screen audio.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use noxa_mediacc_gcc::{
    NoOpPacer, RtcpPacket as GccRtcpPacket, SendSideBwe, SendSideBweConfig, TRANSPORT_CC_URI,
    wall_now,
};
use noxa_netproto::IceServer;
use noxa_traffic::udp::TimedUdpSocket;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Attribute, Interceptor, Packet, Registry, Slot, StreamInfo, TaggedPacket};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_nack, configure_rtcp_reports, configure_twcc_sender_only,
};
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_RTX, MediaEngine,
};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::configuration::{
    RTCBundlePolicy, RTCConfigurationBuilder, RTCIceTransportPolicy,
};
use rtc::peer_connection::event::RTCPeerConnectionEvent;
use rtc::peer_connection::message::TaggedRTCMessage;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit, RTCIceServer,
};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use rtc::rtcp::receiver_report::ReceiverReport as RtcReceiverReport;
use rtc::rtcp::reception_report::ReceptionReport as RtcReceptionReport;
use rtc::rtcp::sender_report::SenderReport as RtcSenderReport;
use rtc::rtcp::transport_feedbacks::transport_layer_cc::{
    PacketStatusChunk as RtcTwccChunk, SymbolTypeTcc, TransportLayerCc as RtcTransportLayerCc,
};
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RTCRtpRtxParameters, RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpSenderId, RTCRtpTransceiverDirection, RTCRtpTransceiverInit};
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::statistics::StatsSelector;
use rtc::statistics::report::RTCStatsReportEntry;

use crate::{
    AUDIO_RATE, AUDIO_TRACK_ID, CLOCK_RATE, Error, H264_FMTP, IceCandidate, MIN_BITRATE, OPUS_FMTP,
    PEER_NATIVE, PeerConnectionState, PeerTransport, RtcpFeedbackPacket, RtpPacket, STREAM_ID,
    TRACK_ID, TransportStats,
};

const H264_PAYLOAD_TYPE: u8 = 102;
const H264_RTX_PAYLOAD_TYPE: u8 = 103;
const OPUS_PAYLOAD_TYPE: u8 = 111;
const UDP_RECV_BUF_SIZE: usize = 16_384;
const TIMEOUT_POLL_INTERVAL: Duration = Duration::from_millis(5);
const REMB_EXPIRY: Duration = Duration::from_secs(8);
const MAX_SENT_SRS: usize = 64;

static NEXT_NATIVE_SSRC: AtomicU32 = AtomicU32::new(0x4e53_0001);

fn allocate_ssrc() -> u32 {
    loop {
        let ssrc = NEXT_NATIVE_SSRC.fetch_add(1, Ordering::Relaxed);
        if ssrc != 0 {
            return ssrc;
        }
    }
}

/// ICE transport policy mirroring `webrtc.ICETransportPolicy`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum IceTransportPolicy {
    /// Gather and use all ICE candidates (host, srflx, relay).
    #[default]
    All,
    /// Relay-only ICE transport policy for private-call address privacy.
    Relay,
}

/// Configuration for [`RtcPeerTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcTransportConfig {
    pub ice_servers: Vec<IceServer>,
    pub ice_transport_policy: IceTransportPolicy,
    pub initial_bitrate: i64,
    pub max_bitrate: i64,
    pub min_bitrate: i64,
    /// Whether to add the publish-only Opus `screenaudio` track alongside the
    /// H.264 `screen` video track.
    pub include_audio: bool,
    /// Explicit UDP bind address (defaults to `0.0.0.0:0`).
    pub bind_addr: Option<SocketAddr>,
    /// Whether to include `127.0.0.1` as a local host candidate.
    pub include_loopback: bool,
}

impl Default for RtcTransportConfig {
    fn default() -> Self {
        Self {
            ice_servers: Vec::new(),
            ice_transport_policy: IceTransportPolicy::All,
            initial_bitrate: 2_500_000,
            max_bitrate: 8_000_000,
            min_bitrate: MIN_BITRATE,
            include_audio: false,
            bind_addr: None,
            include_loopback: false,
        }
    }
}

impl RtcTransportConfig {
    /// Loopback-only configuration bound to `127.0.0.1:0` (equivalent to Go's
    /// `sendertest.LoopbackSettings`).
    #[must_use]
    pub fn loopback(include_audio: bool) -> Self {
        Self {
            include_audio,
            bind_addr: Some(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)),
            include_loopback: true,
            ..Self::default()
        }
    }
}

fn map_connection_state(state: RTCPeerConnectionState) -> PeerConnectionState {
    match state {
        RTCPeerConnectionState::New => PeerConnectionState::New,
        RTCPeerConnectionState::Connecting => PeerConnectionState::Connecting,
        RTCPeerConnectionState::Connected => PeerConnectionState::Connected,
        RTCPeerConnectionState::Disconnected => PeerConnectionState::Disconnected,
        RTCPeerConnectionState::Failed => PeerConnectionState::Failed,
        RTCPeerConnectionState::Closed | RTCPeerConnectionState::Unspecified => {
            PeerConnectionState::Closed
        }
        _ => PeerConnectionState::Closed,
    }
}

fn format_host_candidate(address: IpAddr, port: u16) -> Result<String, Error> {
    let host = CandidateHostConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: address.to_string(),
            port,
            component: 1,
            ..Default::default()
        },
        ..Default::default()
    }
    .new_candidate_host()
    .map_err(|e| Error::Transport(format!("building host candidate: {e}")))?;
    let json = RTCIceCandidate::from(&host)
        .to_json()
        .map_err(|e| Error::Transport(format!("serializing host candidate: {e}")))?;
    Ok(json.candidate)
}

fn discover_local_addrs(bind_addr: SocketAddr, include_loopback: bool) -> Vec<SocketAddr> {
    let port = bind_addr.port();
    if !bind_addr.ip().is_unspecified() {
        return vec![bind_addr];
    }
    let (probe_bind, probe_dest, loopback_ip) = match bind_addr {
        SocketAddr::V4(_) => (
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80)),
            IpAddr::V4(Ipv4Addr::LOCALHOST),
        ),
        SocketAddr::V6(_) => (
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
                80,
                0,
                0,
            )),
            IpAddr::V6(Ipv6Addr::LOCALHOST),
        ),
    };
    let mut ips: Vec<IpAddr> = Vec::new();
    if let Ok(probe) = UdpSocket::bind(probe_bind)
        && probe.connect(probe_dest).is_ok()
        && let Ok(local) = probe.local_addr()
        && !local.ip().is_unspecified()
        && (!local.ip().is_loopback() || include_loopback)
    {
        ips.push(local.ip());
    }
    if include_loopback && !ips.contains(&loopback_ip) {
        ips.push(loopback_ip);
    }
    ips.into_iter()
        .map(|ip| SocketAddr::new(ip, port))
        .collect()
}

fn sanitize_ice_servers(servers: Vec<IceServer>) -> Vec<RTCIceServer> {
    let mut out = Vec::new();
    for s in servers {
        let valid_urls: Vec<String> = s
            .urls
            .into_iter()
            .filter(|u| {
                let probe = RTCIceServer {
                    urls: vec![u.clone()],
                    username: s.username.clone(),
                    credential: s.credential.clone(),
                };
                probe.urls().is_ok()
            })
            .collect();
        if !valid_urls.is_empty() {
            out.push(RTCIceServer {
                urls: valid_urls,
                username: s.username,
                credential: s.credential,
            });
        }
    }
    out
}

fn generate_ephemeral_certificate() -> Result<RTCCertificate, Error> {
    let provider = rtc::crypto::default_provider()
        .map_err(|e| Error::Transport(format!("initializing aws-lc-rs provider: {e}")))?;
    let params = CertificateParams::new(vec!["noxa native sender".to_owned()])
        .map_err(|e| Error::Transport(format!("creating DTLS certificate params: {e}")))?;
    RTCCertificate::generate(
        provider.crypto(),
        rtc::crypto::SignatureScheme::EcdsaP256Sha256,
        params,
    )
    .map_err(|e| Error::Transport(format!("generating DTLS certificate: {e}")))
}

/// RTCP transport-wide feedback in the form the bandwidth estimator takes.
#[must_use]
pub fn convert_twcc(fb: &RtcTransportLayerCc) -> noxa_cc::TransportLayerCc {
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

/// RTP header in the form the bandwidth estimator takes.
#[must_use]
pub fn to_cc_header(h: &rtc::rtp::header::Header) -> noxa_cc::Header {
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

type LocalCandidateHandler = Arc<dyn Fn(IceCandidate) + Send + Sync>;
type RtcpHandler = Arc<dyn Fn(Vec<RtcpFeedbackPacket>) + Send + Sync>;
type EstimateHandler = Arc<dyn Fn(i64) + Send + Sync>;
type ConnectionStateHandler = Arc<dyn Fn(PeerConnectionState) + Send + Sync>;

struct SharedMetrics {
    video_ssrc: u32,
    rtx_ssrc: u32,
    bitrate_bounds: Mutex<(i64, i64)>,
    packets_sent: AtomicU64,
    bytes_sent: AtomicU64,
    retransmitted_packets: AtomicU64,
    retransmitted_bytes: AtomicU64,
    remb_state: Mutex<Option<(i64, Instant)>>,
    has_remote: AtomicBool,
    fraction_lost_bits: AtomicU64,
    rtt_nanos: AtomicU64,
    pending_estimates: Mutex<VecDeque<i64>>,
    pending_rtcp: Mutex<VecDeque<RtcpFeedbackPacket>>,
    estimate_handler: Mutex<Option<EstimateHandler>>,
}

impl SharedMetrics {
    fn new(video_ssrc: u32, rtx_ssrc: u32, min_bitrate: i64, max_bitrate: i64) -> Self {
        let min_b = min_bitrate.min(max_bitrate);
        Self {
            video_ssrc,
            rtx_ssrc,
            bitrate_bounds: Mutex::new((min_b, max_bitrate)),
            packets_sent: AtomicU64::new(0),
            bytes_sent: AtomicU64::new(0),
            retransmitted_packets: AtomicU64::new(0),
            retransmitted_bytes: AtomicU64::new(0),
            remb_state: Mutex::new(None),
            has_remote: AtomicBool::new(false),
            fraction_lost_bits: AtomicU64::new(0),
            rtt_nanos: AtomicU64::new(0),
            pending_estimates: Mutex::new(VecDeque::new()),
            pending_rtcp: Mutex::new(VecDeque::new()),
            estimate_handler: Mutex::new(None),
        }
    }

    fn set_bitrate_bounds(&self, min_bitrate: i64, max_bitrate: i64) {
        let min_b = min_bitrate.min(max_bitrate);
        *self
            .bitrate_bounds
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = (min_b, max_bitrate);
    }

    fn bitrate_bounds(&self) -> (i64, i64) {
        *self
            .bitrate_bounds
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    fn update_remb(&self, bps: i64, now: Instant) {
        let (min, max) = self.bitrate_bounds();
        let clamped = bps.clamp(min, max);
        *self.remb_state.lock().unwrap_or_else(|e| e.into_inner()) = Some((clamped, now));
    }

    fn expire_remb_if_needed(&self, gcc_bps: i64, now: Instant) {
        let expired_remb = {
            let mut guard = self.remb_state.lock().unwrap_or_else(|e| e.into_inner());
            match *guard {
                Some((bps, updated_at))
                    if now.saturating_duration_since(updated_at) >= REMB_EXPIRY =>
                {
                    *guard = None;
                    Some(bps)
                }
                _ => None,
            }
        };
        if let Some(old_remb) = expired_remb {
            let (min, max) = self.bitrate_bounds();
            let old_eff = if old_remb > 0 {
                gcc_bps.min(old_remb)
            } else {
                gcc_bps
            }
            .clamp(min, max);
            let new_eff = gcc_bps.clamp(min, max);
            if new_eff != old_eff {
                self.queue_estimate(new_eff);
            }
        }
    }

    fn effective_bitrate_at(&self, gcc_bps: i64, now: Instant) -> i64 {
        let remb = {
            let mut guard = self.remb_state.lock().unwrap_or_else(|e| e.into_inner());
            match *guard {
                Some((bps, updated_at))
                    if now.saturating_duration_since(updated_at) < REMB_EXPIRY =>
                {
                    bps
                }
                Some(_) => {
                    *guard = None;
                    0
                }
                None => 0,
            }
        };
        let (min, max) = self.bitrate_bounds();
        let raw = if remb > 0 { gcc_bps.min(remb) } else { gcc_bps };
        raw.clamp(min, max)
    }

    fn effective_bitrate(&self, gcc_bps: i64) -> i64 {
        self.effective_bitrate_at(gcc_bps, Instant::now())
    }

    fn queue_estimate(&self, bps: i64) {
        self.pending_estimates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(bps);
    }

    fn drain_estimates(&self) -> Vec<i64> {
        self.pending_estimates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    fn queue_rtcp(&self, pkt: RtcpFeedbackPacket) {
        self.pending_rtcp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(pkt);
    }

    fn drain_rtcp(&self) -> Vec<RtcpFeedbackPacket> {
        self.pending_rtcp
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }
}

/// Marks inbound RTCP packets with `DeliverToApplication` so PLI/FIR reach
/// `poll_read()` instead of being swallowed by default interceptors.
#[derive(Default)]
struct DeliverRtcpInterceptor {
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for DeliverRtcpInterceptor {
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

impl Interceptor for DeliverRtcpInterceptor {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

/// Wire-most interceptor feeding `noxa_mediacc_gcc::SendSideBwe` on outbound
/// RTP sends and inbound TWCC/REMB/SR/RR feedback, filtering video PLI/FIR,
/// computing RFC 3550 RTT from SR/RR timestamps, and recording primary & RTX
/// outbound packet/byte counters.
struct GccAndStatsInterceptor {
    bwe: Arc<RwLock<Arc<SendSideBwe>>>,
    metrics: Arc<SharedMetrics>,
    twcc_ext_by_ssrc: HashMap<u32, u8>,
    rtx_to_primary: HashMap<u32, u32>,
    sent_srs: VecDeque<(u32, Instant)>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl GccAndStatsInterceptor {
    fn new(bwe: Arc<RwLock<Arc<SendSideBwe>>>, metrics: Arc<SharedMetrics>) -> Self {
        Self {
            bwe,
            metrics,
            twcc_ext_by_ssrc: HashMap::new(),
            rtx_to_primary: HashMap::new(),
            sent_srs: VecDeque::new(),
            read: VecDeque::new(),
            write: VecDeque::new(),
        }
    }

    fn current_bwe(&self) -> Arc<SendSideBwe> {
        Arc::clone(&self.bwe.read().unwrap_or_else(|e| e.into_inner()))
    }

    fn record_sent_sr(&mut self, lsr: u32, now: Instant) {
        if lsr == 0 {
            return;
        }
        if let Some(pos) = self.sent_srs.iter().position(|(k, _)| *k == lsr) {
            self.sent_srs.remove(pos);
        }
        self.sent_srs.push_back((lsr, now));
        while self.sent_srs.len() > MAX_SENT_SRS {
            self.sent_srs.pop_front();
        }
    }

    fn record_reception_report(&self, report: &RtcReceptionReport, now: Instant) {
        if report.ssrc != self.metrics.video_ssrc {
            return;
        }
        self.metrics.has_remote.store(true, Ordering::Release);
        let frac = f64::from(report.fraction_lost) / 256.0;
        self.metrics
            .fraction_lost_bits
            .store(frac.to_bits(), Ordering::Release);
        if report.last_sender_report != 0
            && let Some((_, send_time)) = self
                .sent_srs
                .iter()
                .rev()
                .find(|(lsr, _)| *lsr == report.last_sender_report)
        {
            let total = now.saturating_duration_since(*send_time);
            let dlsr_nanos = ((u128::from(report.delay) * 1_000_000_000) >> 16) as u64;
            let rtt = total.saturating_sub(Duration::from_nanos(dlsr_nanos));
            let rtt_nanos = u64::try_from(rtt.as_nanos()).unwrap_or(u64::MAX);
            self.metrics.rtt_nanos.store(rtt_nanos, Ordering::Release);
        }
    }
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for GccAndStatsInterceptor {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), RtcError> {
        let now = msg.now;
        if let Packet::Rtcp(ref pkts) = msg.message.packet {
            let bwe = self.current_bwe();
            for pkt in pkts {
                if let Some(twcc) = pkt.as_any().downcast_ref::<RtcTransportLayerCc>() {
                    let cc_fb = convert_twcc(twcc);
                    let _ = bwe.write_rtcp(&[GccRtcpPacket::TransportLayerCc(cc_fb)]);
                } else if let Some(remb) = pkt
                    .as_any()
                    .downcast_ref::<ReceiverEstimatedMaximumBitrate>()
                {
                    if (remb.ssrcs.is_empty() || remb.ssrcs.contains(&self.metrics.video_ssrc))
                        && remb.bitrate.is_finite()
                        && remb.bitrate > 0.0
                    {
                        self.metrics.update_remb(remb.bitrate as i64, now);
                        let effective = self
                            .metrics
                            .effective_bitrate_at(bwe.get_target_bitrate(), now);
                        self.metrics.queue_estimate(effective);
                    }
                } else if let Some(pli) = pkt.as_any().downcast_ref::<PictureLossIndication>() {
                    if pli.media_ssrc == self.metrics.video_ssrc || pli.media_ssrc == 0 {
                        self.metrics
                            .queue_rtcp(RtcpFeedbackPacket::PictureLossIndication {
                                media_ssrc: pli.media_ssrc,
                            });
                    }
                } else if let Some(fir) = pkt.as_any().downcast_ref::<FullIntraRequest>() {
                    if fir.fir.is_empty() {
                        if fir.media_ssrc == self.metrics.video_ssrc || fir.media_ssrc == 0 {
                            self.metrics
                                .queue_rtcp(RtcpFeedbackPacket::FullIntraRequest {
                                    media_ssrc: fir.media_ssrc,
                                });
                        }
                    } else {
                        for entry in &fir.fir {
                            if entry.ssrc == self.metrics.video_ssrc {
                                self.metrics
                                    .queue_rtcp(RtcpFeedbackPacket::FullIntraRequest {
                                        media_ssrc: entry.ssrc,
                                    });
                            }
                        }
                    }
                } else if let Some(rr) = pkt.as_any().downcast_ref::<RtcReceiverReport>() {
                    for report in &rr.reports {
                        self.record_reception_report(report, now);
                    }
                } else if let Some(sr) = pkt.as_any().downcast_ref::<RtcSenderReport>() {
                    for report in &sr.reports {
                        self.record_reception_report(report, now);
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
        let is_retransmit = msg.message.has(&Attribute::Retransmission);
        let now = msg.now;
        match msg.message.packet {
            Packet::Rtp(ref rtc_pkt) => {
                let ssrc = rtc_pkt.header.ssrc;
                let payload_len = rtc_pkt.payload.len() as u64;
                if ssrc == self.metrics.rtx_ssrc
                    || self.rtx_to_primary.contains_key(&ssrc)
                    || is_retransmit
                {
                    self.metrics
                        .retransmitted_packets
                        .fetch_add(1, Ordering::Relaxed);
                    self.metrics
                        .retransmitted_bytes
                        .fetch_add(payload_len, Ordering::Relaxed);
                } else if ssrc == self.metrics.video_ssrc {
                    self.metrics.packets_sent.fetch_add(1, Ordering::Relaxed);
                    self.metrics
                        .bytes_sent
                        .fetch_add(payload_len, Ordering::Relaxed);
                }
                let cc_hdr = to_cc_header(&rtc_pkt.header);
                let twcc_id = self.twcc_ext_by_ssrc.get(&ssrc).copied();
                let bwe = self.current_bwe();
                let _ = bwe.on_sent(wall_now(), &cc_hdr, rtc_pkt.payload.len() as i64, twcc_id);
            }
            Packet::Rtcp(ref pkts) => {
                for pkt in pkts {
                    if let Some(sr) = pkt.as_any().downcast_ref::<RtcSenderReport>()
                        && sr.ssrc == self.metrics.video_ssrc
                    {
                        let lsr = (sr.ntp_time >> 16) as u32;
                        self.record_sent_sr(lsr, now);
                    }
                }
            }
            _ => {}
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

impl Interceptor for GccAndStatsInterceptor {
    fn bind_local_stream(&mut self, info: &StreamInfo) {
        let twcc_id = info
            .rtp_header_extensions
            .iter()
            .find(|e| e.uri == TRANSPORT_CC_URI)
            .and_then(|e| u8::try_from(e.id).ok())
            .filter(|&id| id != 0);
        if let Some(id) = twcc_id {
            self.twcc_ext_by_ssrc.insert(info.ssrc, id);
        }
        if let Some(rtx) = info.ssrc_rtx {
            self.rtx_to_primary.insert(rtx, info.ssrc);
        }
    }

    fn unbind_local_stream(&mut self, info: &StreamInfo) {
        self.twcc_ext_by_ssrc.remove(&info.ssrc);
        if let Some(rtx) = info.ssrc_rtx {
            self.rtx_to_primary.remove(&rtx);
        }
    }

    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

struct RtcState {
    pc: RTCPeerConnection,
    connection_state: PeerConnectionState,
    video_sender_id: RTCRtpSenderId,
    audio_sender_id: Option<RTCRtpSenderId>,
    video_pt: Option<u8>,
    audio_pt: Option<u8>,
    local_candidates_added: bool,
}

impl RtcState {
    fn drain_writes(&mut self) -> Vec<(BytesMut, SocketAddr)> {
        let mut out = Vec::new();
        while let Some(msg) = self.pc.poll_write() {
            out.push((msg.message, msg.transport.peer_addr));
        }
        out
    }

    fn resolve_video_pt(&mut self) -> u8 {
        if let Some(pt) = self.video_pt {
            return pt;
        }
        let pt = self
            .pc
            .rtp_sender(self.video_sender_id)
            .and_then(|mut s| {
                let params = s.get_parameters();
                params
                    .rtp_parameters
                    .codecs
                    .iter()
                    .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264))
                    .or_else(|| params.rtp_parameters.codecs.first())
                    .map(|c| c.payload_type)
            })
            .unwrap_or(H264_PAYLOAD_TYPE);
        self.video_pt = Some(pt);
        pt
    }

    fn resolve_audio_pt(&mut self) -> u8 {
        if let Some(pt) = self.audio_pt {
            return pt;
        }
        let pt = self
            .audio_sender_id
            .and_then(|sid| self.pc.rtp_sender(sid))
            .and_then(|mut s| {
                let params = s.get_parameters();
                params
                    .rtp_parameters
                    .codecs
                    .iter()
                    .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS))
                    .or_else(|| params.rtp_parameters.codecs.first())
                    .map(|c| c.payload_type)
            })
            .unwrap_or(OPUS_PAYLOAD_TYPE);
        self.audio_pt = Some(pt);
        pt
    }
}

#[derive(Default)]
struct Callbacks {
    local_candidate: Option<LocalCandidateHandler>,
    rtcp: Option<RtcpHandler>,
    connection_state: Option<ConnectionStateHandler>,
}

struct TransportInner {
    state: Mutex<RtcState>,
    socket: RwLock<Option<TimedUdpSocket>>,
    local_addrs: Vec<SocketAddr>,
    local_candidate_lines: Vec<String>,
    video_ssrc: u32,
    rtx_ssrc: u32,
    audio_ssrc: u32,
    bwe: Arc<RwLock<Arc<SendSideBwe>>>,
    metrics: Arc<SharedMetrics>,
    callbacks: Mutex<Callbacks>,
    closed: AtomicBool,
}

impl TransportInner {
    fn send_datagrams(&self, datagrams: Vec<(BytesMut, SocketAddr)>) -> Result<(), Error> {
        let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
        let Some(sock) = guard.as_ref() else {
            return Err(Error::Closed);
        };
        let mut first_err: Option<Error> = None;
        for (data, to) in datagrams {
            if let Err(e) = sock.send_to(&data, to)
                && first_err.is_none()
            {
                first_err = Some(Error::Transport(format!("udp send_to {to}: {e}")));
            }
        }
        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    fn send_datagrams_best_effort(&self, datagrams: Vec<(BytesMut, SocketAddr)>) {
        let _ = self.send_datagrams(datagrams);
    }

    fn resolve_local_addr(&self, from: SocketAddr) -> SocketAddr {
        if from.ip().is_loopback() {
            self.local_addrs
                .iter()
                .copied()
                .find(|a| a.ip().is_loopback())
                .or_else(|| self.local_addrs.first().copied())
                .unwrap_or(from)
        } else {
            self.local_addrs
                .iter()
                .copied()
                .find(|a| !a.ip().is_loopback())
                .or_else(|| self.local_addrs.first().copied())
                .unwrap_or(from)
        }
    }

    fn handle_datagram(&self, data: &[u8], from: SocketAddr) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let local_addr = self.resolve_local_addr(from);
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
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

    fn poll_timeout_and_pump(&self, now: Instant) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.pc.poll_timeout().is_some_and(|at| at <= now) {
                let _ = st.pc.handle_timeout(now);
            }
        }
        let gcc_bps = self
            .bwe
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get_target_bitrate();
        self.metrics.expire_remb_if_needed(gcc_bps, now);
        self.pump_events_and_flush();
    }

    fn pump_events_and_flush(&self) {
        let mut state_changes = Vec::new();
        let mut ice_candidates = Vec::new();
        let outbound: Vec<(BytesMut, SocketAddr)>;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = st.pc.poll_event() {
                match ev {
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(s) => {
                        let mapped = map_connection_state(s);
                        st.connection_state = mapped;
                        state_changes.push(mapped);
                    }
                    RTCPeerConnectionEvent::OnIceCandidateEvent(ice_ev) => {
                        if let Ok(json) = ice_ev.candidate.to_json()
                            && !json.candidate.is_empty()
                        {
                            ice_candidates.push(IceCandidate {
                                candidate: json.candidate,
                                sdp_mid: json.sdp_mid.unwrap_or_else(|| "0".to_owned()),
                                sdp_mline_index: json.sdp_mline_index.unwrap_or(0),
                                peer: PEER_NATIVE.to_owned(),
                            });
                        }
                    }
                    _ => {}
                }
            }

            // Drain application-delivered RTCP packets so the queue stays bounded
            // (filtered PLI/FIR are already captured in GccAndStatsInterceptor).
            while let Some(TaggedRTCMessage { .. }) = st.pc.poll_read() {}

            outbound = st.drain_writes();
        }

        self.send_datagrams_best_effort(outbound);

        let rtcp_feedback = self.metrics.drain_rtcp();
        let pending_estimates = self.metrics.drain_estimates();

        let (on_cand, on_rtcp, on_state) = {
            let cbs = self.callbacks.lock().unwrap_or_else(|e| e.into_inner());
            (
                cbs.local_candidate.clone(),
                cbs.rtcp.clone(),
                cbs.connection_state.clone(),
            )
        };
        let on_estimate = self
            .metrics
            .estimate_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        if let Some(cb) = on_cand {
            for cand in ice_candidates {
                cb(cand);
            }
        }
        if let Some(cb) = on_state {
            for state in state_changes {
                cb(state);
            }
        }
        if !rtcp_feedback.is_empty()
            && let Some(cb) = on_rtcp
        {
            cb(rtcp_feedback);
        }
        if let Some(cb) = on_estimate {
            for bps in pending_estimates {
                cb(bps);
            }
        }
    }
}

/// Live `rtc` 0.21.5 + `noxa-mediacc-gcc` implementation of [`PeerTransport`].
pub struct RtcPeerTransport {
    inner: Arc<TransportInner>,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl RtcPeerTransport {
    /// Creates a live publish-only WebRTC transport with H.264 video (and
    /// optional Opus audio), NACK/RTX, RTCP reports, TWCC, and GCC send-side
    /// bandwidth estimation.
    pub fn new(cfg: RtcTransportConfig) -> Result<Self, Error> {
        if cfg.ice_transport_policy == IceTransportPolicy::Relay {
            return Err(Error::Transport(
                "IceTransportPolicy::Relay is not supported: sans-IO rtc-ice 0.21.5 does not perform TURN relay allocations; refusing to leak host candidates".to_owned(),
            ));
        }

        let max_bitrate = if cfg.max_bitrate <= 0 {
            8_000_000
        } else {
            cfg.max_bitrate
        };
        let min_bitrate = if cfg.min_bitrate <= 0 {
            MIN_BITRATE
        } else {
            cfg.min_bitrate
        }
        .min(max_bitrate);
        let initial_bitrate = if cfg.initial_bitrate <= 0 {
            2_500_000_i64.min(max_bitrate)
        } else {
            cfg.initial_bitrate
        }
        .clamp(min_bitrate, max_bitrate);

        let bind_addr = cfg
            .bind_addr
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
        let socket = UdpSocket::bind(bind_addr).map_err(|e| {
            Error::Transport(format!("binding native sender UDP socket {bind_addr}: {e}"))
        })?;
        let bound_addr = socket
            .local_addr()
            .map_err(|e| Error::Transport(format!("reading native sender UDP addr: {e}")))?;
        let socket = TimedUdpSocket::new(socket, Duration::from_millis(5))
            .map_err(|e| Error::Transport(format!("setting UDP read timeout: {e}")))?;

        let local_addrs = discover_local_addrs(bound_addr, cfg.include_loopback);
        let mut local_candidate_lines = Vec::with_capacity(local_addrs.len());
        for addr in &local_addrs {
            local_candidate_lines.push(format_host_candidate(addr.ip(), addr.port())?);
        }

        let mut media = MediaEngine::default();
        let feedback = vec![
            RTCPFeedback {
                typ: "goog-remb".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "transport-cc".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "ccm".to_owned(),
                parameter: "fir".to_owned(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: String::new(),
            },
            RTCPFeedback {
                typ: "nack".to_owned(),
                parameter: "pli".to_owned(),
            },
        ];
        media
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_H264.to_owned(),
                        clock_rate: CLOCK_RATE,
                        channels: 0,
                        sdp_fmtp_line: H264_FMTP.to_owned(),
                        rtcp_feedback: feedback,
                    },
                    payload_type: H264_PAYLOAD_TYPE,
                },
                RtpCodecKind::Video,
            )
            .map_err(|e| Error::Transport(format!("registering H.264 codec: {e}")))?;
        media
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_RTX.to_owned(),
                        clock_rate: CLOCK_RATE,
                        channels: 0,
                        sdp_fmtp_line: format!("apt={H264_PAYLOAD_TYPE}"),
                        rtcp_feedback: vec![],
                    },
                    payload_type: H264_RTX_PAYLOAD_TYPE,
                },
                RtpCodecKind::Video,
            )
            .map_err(|e| Error::Transport(format!("registering RTX codec: {e}")))?;
        media
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: AUDIO_RATE,
                        channels: 2,
                        sdp_fmtp_line: OPUS_FMTP.to_owned(),
                        rtcp_feedback: vec![],
                    },
                    payload_type: OPUS_PAYLOAD_TYPE,
                },
                RtpCodecKind::Audio,
            )
            .map_err(|e| Error::Transport(format!("registering Opus codec: {e}")))?;

        let video_ssrc = allocate_ssrc();
        let rtx_ssrc = allocate_ssrc();
        let audio_ssrc = if cfg.include_audio {
            allocate_ssrc()
        } else {
            0
        };

        let metrics = Arc::new(SharedMetrics::new(
            video_ssrc,
            rtx_ssrc,
            min_bitrate,
            max_bitrate,
        ));
        let bwe_inst = build_send_side_bwe(
            initial_bitrate,
            min_bitrate,
            max_bitrate,
            Arc::clone(&metrics),
        );
        let bwe = Arc::new(RwLock::new(bwe_inst));

        let registry = Registry::new()
            .with(
                Slot::from(500),
                GccAndStatsInterceptor::new(Arc::clone(&bwe), Arc::clone(&metrics)),
            )
            .with(Slot::from(14_000), DeliverRtcpInterceptor::default());
        let registry = configure_nack(registry, &mut media);
        let registry = configure_twcc_sender_only(registry, &mut media)
            .map_err(|e| Error::Transport(format!("configuring TWCC sender interceptor: {e}")))?;
        let registry = configure_rtcp_reports(registry);

        let certificate = generate_ephemeral_certificate()?;
        let rtc_ice = sanitize_ice_servers(cfg.ice_servers);
        let rtc_policy = match cfg.ice_transport_policy {
            IceTransportPolicy::All => RTCIceTransportPolicy::All,
            IceTransportPolicy::Relay => RTCIceTransportPolicy::Relay,
        };

        let mut cfg_builder = RTCConfigurationBuilder::new()
            .with_certificates(vec![certificate])
            .with_bundle_policy(RTCBundlePolicy::MaxBundle)
            .with_ice_transport_policy(rtc_policy);
        if !rtc_ice.is_empty() {
            cfg_builder = cfg_builder.with_ice_servers(rtc_ice);
        }

        let mut pc = RTCPeerConnectionBuilder::new()
            .with_configuration(cfg_builder.build())
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_multicast_dns_mode(MulticastDnsMode::Disabled)
                    .build(),
            )
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .build(Instant::now())
            .map_err(|e| Error::Transport(format!("building native peer connection: {e}")))?;

        let video_track = MediaStreamTrack::new(
            STREAM_ID.to_owned(),
            TRACK_ID.to_owned(),
            TRACK_ID.to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(video_ssrc),
                    rtx: Some(RTCRtpRtxParameters { ssrc: rtx_ssrc }),
                    ..Default::default()
                },
                ..Default::default()
            }],
        );
        let video_tid = pc
            .add_transceiver_from_track(
                video_track,
                Some(RTCRtpTransceiverInit {
                    direction: RTCRtpTransceiverDirection::Sendonly,
                    streams: vec![STREAM_ID.to_owned()],
                    send_encodings: vec![],
                }),
            )
            .map_err(|e| Error::Transport(format!("adding video transceiver: {e}")))?;
        let video_sender_id = RTCRtpSenderId::from(video_tid);

        let audio_sender_id = if cfg.include_audio {
            let audio_track = MediaStreamTrack::new(
                STREAM_ID.to_owned(),
                AUDIO_TRACK_ID.to_owned(),
                AUDIO_TRACK_ID.to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(audio_ssrc),
                        ..Default::default()
                    },
                    ..Default::default()
                }],
            );
            let audio_tid = pc
                .add_transceiver_from_track(
                    audio_track,
                    Some(RTCRtpTransceiverInit {
                        direction: RTCRtpTransceiverDirection::Sendonly,
                        streams: vec![STREAM_ID.to_owned()],
                        send_encodings: vec![],
                    }),
                )
                .map_err(|e| Error::Transport(format!("adding audio transceiver: {e}")))?;
            Some(RTCRtpSenderId::from(audio_tid))
        } else {
            None
        };

        let inner = Arc::new(TransportInner {
            state: Mutex::new(RtcState {
                pc,
                connection_state: PeerConnectionState::New,
                video_sender_id,
                audio_sender_id,
                video_pt: None,
                audio_pt: None,
                local_candidates_added: false,
            }),
            socket: RwLock::new(Some(socket)),
            local_addrs,
            local_candidate_lines,
            video_ssrc,
            rtx_ssrc,
            audio_ssrc,
            bwe,
            metrics,
            callbacks: Mutex::new(Callbacks::default()),
            closed: AtomicBool::new(false),
        });

        let worker = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("noxa-native-rtc".to_owned())
            .spawn(move || {
                let mut buf = [0u8; UDP_RECV_BUF_SIZE];
                let mut last_timeout_poll = Instant::now();
                while !worker.closed.load(Ordering::Acquire) {
                    let recv_res = {
                        let guard = worker.socket.read().unwrap_or_else(|e| e.into_inner());
                        match guard.as_ref() {
                            Some(sock) => sock.recv_from(&mut buf),
                            None => break,
                        }
                    };
                    let mut timed_out = false;
                    match recv_res {
                        Ok((n, from)) => worker.handle_datagram(&buf[..n], from),
                        Err(err)
                            if matches!(
                                err.kind(),
                                std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut
                                    | std::io::ErrorKind::Interrupted
                            ) =>
                        {
                            timed_out = true;
                        }
                        Err(_) => {
                            if worker.closed.load(Ordering::Acquire) {
                                break;
                            }
                            thread::sleep(Duration::from_millis(1));
                            timed_out = true;
                        }
                    }
                    let now = Instant::now();
                    if timed_out
                        || now.saturating_duration_since(last_timeout_poll) >= TIMEOUT_POLL_INTERVAL
                    {
                        last_timeout_poll = now;
                        worker.poll_timeout_and_pump(now);
                    }
                }
            })
            .map_err(|e| Error::Transport(format!("spawning native sender UDP thread: {e}")))?;

        Ok(Self {
            inner,
            driver: Mutex::new(Some(handle)),
        })
    }

    /// Accesses the underlying `noxa-mediacc-gcc` send-side bandwidth estimator.
    #[must_use]
    pub fn bwe(&self) -> Arc<SendSideBwe> {
        Arc::clone(&self.inner.bwe.read().unwrap_or_else(|e| e.into_inner()))
    }

    /// Returns the local UDP socket address bound by this transport.
    #[must_use]
    pub fn local_udp_addr(&self) -> Option<SocketAddr> {
        self.inner
            .socket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|s| s.local_addr().ok())
    }

    fn close_sync(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        *self
            .inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Callbacks::default();
        *self
            .inner
            .metrics
            .estimate_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let _ = self.inner.metrics.drain_estimates();
        let _ = self.inner.metrics.drain_rtcp();
        let _ = self
            .inner
            .bwe
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .close();
        let outbound = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.pc.close();
            st.connection_state = PeerConnectionState::Closed;
            st.drain_writes()
        };
        self.inner.send_datagrams_best_effort(outbound);
        let _ = self
            .inner
            .socket
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take()
            && handle.thread().id() != thread::current().id()
        {
            let _ = handle.join();
        }
    }
}

impl Drop for RtcPeerTransport {
    fn drop(&mut self) {
        self.close_sync();
    }
}

impl PeerTransport for RtcPeerTransport {
    fn video_ssrc(&self) -> u32 {
        self.inner.video_ssrc
    }

    fn rtx_ssrc(&self) -> u32 {
        self.inner.rtx_ssrc
    }

    fn audio_ssrc(&self) -> u32 {
        self.inner.audio_ssrc
    }

    fn set_local_candidate_handler(&self, handler: LocalCandidateHandler) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_candidate = Some(handler);
    }

    fn set_rtcp_handler(&self, handler: RtcpHandler) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .rtcp = Some(handler);
    }

    fn set_estimate_handler(&self, handler: EstimateHandler) {
        *self
            .inner
            .metrics
            .estimate_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(handler);
    }

    fn set_connection_state_handler(&self, handler: ConnectionStateHandler) {
        self.inner
            .callbacks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connection_state = Some(handler);
    }

    fn configure_bitrate(&self, initial_bitrate: i64, min_bitrate: i64, max_bitrate: i64) {
        if self.inner.closed.load(Ordering::Acquire) {
            return;
        }
        let max_bps = if max_bitrate <= 0 {
            8_000_000
        } else {
            max_bitrate
        };
        let min_bps = if min_bitrate <= 0 {
            MIN_BITRATE
        } else {
            min_bitrate
        }
        .min(max_bps);
        let init_bps = if initial_bitrate <= 0 {
            2_500_000_i64.min(max_bps)
        } else {
            initial_bitrate
        }
        .clamp(min_bps, max_bps);

        self.inner.metrics.set_bitrate_bounds(min_bps, max_bps);
        let replacement =
            build_send_side_bwe(init_bps, min_bps, max_bps, Arc::clone(&self.inner.metrics));
        let previous = {
            let mut slot = self.inner.bwe.write().unwrap_or_else(|e| e.into_inner());
            std::mem::replace(&mut *slot, replacement)
        };
        let _ = previous.close();
    }

    fn create_offer_sdp(&self, has_audio: bool) -> Result<String, Error> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let offer_sdp = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            if has_audio != st.audio_sender_id.is_some() {
                return Err(Error::Transport(format!(
                    "RtcPeerTransport include_audio ({}) does not match Sender audio track configuration ({has_audio})",
                    st.audio_sender_id.is_some()
                )));
            }
            if !st.local_candidates_added {
                for line in &self.inner.local_candidate_lines {
                    let _ = st.pc.add_local_candidate(RTCIceCandidateInit {
                        candidate: line.clone(),
                        ..Default::default()
                    });
                }
                let _ = st.pc.add_local_candidate(RTCIceCandidateInit::default());
                st.local_candidates_added = true;
            }
            let offer = st
                .pc
                .create_offer(None)
                .map_err(|e| Error::Transport(format!("creating native offer: {e}")))?;
            let wire_sdp = offer.sdp.clone();
            st.pc
                .set_local_description(Instant::now(), offer)
                .map_err(|e| Error::Transport(format!("setting local native offer: {e}")))?;
            wire_sdp
        };

        // OnIceCandidateEvent queued by add_local_candidate is drained here and
        // delivered once through Sender's local_candidate handler.
        self.inner.pump_events_and_flush();
        Ok(offer_sdp)
    }

    fn set_remote_answer_sdp(&self, sdp: &str) -> Result<(), Error> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let answer = RTCSessionDescription::answer(sdp.to_owned())
            .map_err(|e| Error::Transport(format!("parsing native answer: {e}")))?;
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pc
                .set_remote_description(Instant::now(), answer)
                .map_err(|e| Error::Transport(format!("setting remote native answer: {e}")))?;
            st.video_pt = None;
            st.audio_pt = None;
        }
        self.inner.pump_events_and_flush();
        Ok(())
    }

    fn add_ice_candidate(&self, candidate: IceCandidate) -> Result<(), Error> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let stripped = candidate
            .candidate
            .strip_prefix("a=")
            .unwrap_or(&candidate.candidate)
            .to_owned();
        let init = RTCIceCandidateInit {
            candidate: stripped,
            sdp_mid: Some(candidate.sdp_mid),
            sdp_mline_index: Some(candidate.sdp_mline_index),
            ..Default::default()
        };
        {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            st.pc
                .add_remote_candidate(init)
                .map_err(|e| Error::Transport(format!("adding remote candidate: {e}")))?;
        }
        self.inner.pump_events_and_flush();
        Ok(())
    }

    fn connection_state(&self) -> PeerConnectionState {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connection_state
    }

    fn write_video_rtp(&self, packet: &RtpPacket) -> Result<(), Error> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let outbound = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let pt = st.resolve_video_pt();
            let rtc_pkt = rtc::rtp::Packet {
                header: rtc::rtp::header::Header {
                    version: packet.header.version,
                    padding: false,
                    extension: false,
                    marker: packet.header.marker,
                    payload_type: pt,
                    sequence_number: packet.header.sequence_number,
                    timestamp: packet.header.timestamp,
                    ssrc: self.inner.video_ssrc,
                    csrc: Vec::new(),
                    extension_profile: 0,
                    extensions: Vec::new(),
                    extensions_padding: 0,
                },
                payload: Bytes::copy_from_slice(&packet.payload),
            };
            let video_sender_id = st.video_sender_id;
            if let Some(mut sender) = st.pc.rtp_sender(video_sender_id) {
                sender
                    .write_rtp(Instant::now(), rtc_pkt)
                    .map_err(|e| Error::Transport(format!("writing video RTP: {e}")))?;
            } else {
                return Err(Error::Transport("video RTP sender unavailable".to_owned()));
            }
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound)
    }

    fn write_audio_rtp(&self, packet: &RtpPacket) -> Result<(), Error> {
        if self.inner.closed.load(Ordering::Acquire) {
            return Err(Error::Closed);
        }
        let outbound = {
            let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(audio_sender_id) = st.audio_sender_id else {
                return Err(Error::NoAudioTrack);
            };
            let pt = st.resolve_audio_pt();
            let rtc_pkt = rtc::rtp::Packet {
                header: rtc::rtp::header::Header {
                    version: packet.header.version,
                    padding: false,
                    extension: false,
                    marker: packet.header.marker,
                    payload_type: pt,
                    sequence_number: packet.header.sequence_number,
                    timestamp: packet.header.timestamp,
                    ssrc: self.inner.audio_ssrc,
                    csrc: Vec::new(),
                    extension_profile: 0,
                    extensions: Vec::new(),
                    extensions_padding: 0,
                },
                payload: Bytes::copy_from_slice(&packet.payload),
            };
            if let Some(mut sender) = st.pc.rtp_sender(audio_sender_id) {
                sender
                    .write_rtp(Instant::now(), rtc_pkt)
                    .map_err(|e| Error::Transport(format!("writing audio RTP: {e}")))?;
            } else {
                return Err(Error::Transport("audio RTP sender unavailable".to_owned()));
            }
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound)
    }

    fn transport_stats(&self) -> TransportStats {
        let bwe = self.bwe();
        let metrics_has_remote = self.inner.metrics.has_remote.load(Ordering::Acquire);
        let mut out = TransportStats {
            packets_sent: self.inner.metrics.packets_sent.load(Ordering::Relaxed),
            bytes_sent: self.inner.metrics.bytes_sent.load(Ordering::Relaxed),
            retransmitted_packets: self
                .inner
                .metrics
                .retransmitted_packets
                .load(Ordering::Relaxed),
            retransmitted_bytes: self
                .inner
                .metrics
                .retransmitted_bytes
                .load(Ordering::Relaxed),
            estimate_bps: self
                .inner
                .metrics
                .effective_bitrate(bwe.get_target_bitrate()),
            has_remote: metrics_has_remote,
            fraction_lost: f64::from_bits(
                self.inner
                    .metrics
                    .fraction_lost_bits
                    .load(Ordering::Acquire),
            ),
            rtt: Duration::from_nanos(self.inner.metrics.rtt_nanos.load(Ordering::Acquire)),
        };

        if !self.inner.closed.load(Ordering::Acquire) {
            let report = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pc.get_stats(Instant::now(), StatsSelector::None)
            };
            for entry in report.iter() {
                if let RTCStatsReportEntry::RemoteInboundRtp(stat) = entry
                    && stat.received_rtp_stream_stats.rtp_stream_stats.ssrc == self.inner.video_ssrc
                    && (stat.round_trip_time > 0.0
                        || stat.received_rtp_stream_stats.packets_received > 0)
                {
                    out.has_remote = true;
                    if !metrics_has_remote {
                        out.fraction_lost = stat.fraction_lost;
                    }
                    if stat.round_trip_time > 0.0 && stat.round_trip_time.is_finite() {
                        out.rtt = Duration::from_secs_f64(stat.round_trip_time);
                    }
                }
            }
        }
        out
    }

    fn close(&self) -> Result<(), Error> {
        self.close_sync();
        Ok(())
    }
}

fn build_send_side_bwe(
    initial_bitrate: i64,
    min_bitrate: i64,
    max_bitrate: i64,
    metrics: Arc<SharedMetrics>,
) -> Arc<SendSideBwe> {
    let bwe = Arc::new(SendSideBwe::new(SendSideBweConfig {
        initial_bitrate,
        min_bitrate,
        max_bitrate,
        pacer: Some(Arc::new(NoOpPacer::new())),
        ..SendSideBweConfig::default()
    }));
    bwe.on_target_bitrate_change(move |bps| {
        let effective = metrics.effective_bitrate(bps);
        metrics.queue_estimate(effective);
    });
    bwe
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtc::interceptor::TaggedPacket;
    use rtc::rtcp::payload_feedbacks::full_intra_request::FirEntry;

    fn make_tagged_rtcp(now: Instant, pkts: Vec<Box<dyn rtc::rtcp::Packet>>) -> TaggedPacket {
        TaggedPacket {
            now,
            transport: TransportContext::default(),
            message: rtc::interceptor::AttributedPacket::new(Packet::Rtcp(pkts)),
        }
    }

    fn make_interceptor(
        video_ssrc: u32,
        initial: i64,
        min: i64,
        max: i64,
    ) -> (GccAndStatsInterceptor, Arc<SharedMetrics>) {
        let metrics = Arc::new(SharedMetrics::new(video_ssrc, video_ssrc + 1, min, max));
        let bwe = Arc::new(RwLock::new(build_send_side_bwe(
            initial,
            min,
            max,
            Arc::clone(&metrics),
        )));
        (
            GccAndStatsInterceptor::new(bwe, Arc::clone(&metrics)),
            metrics,
        )
    }

    #[test]
    fn relay_policy_fails_closed_without_leaking_host_candidates() {
        let err = match RtcPeerTransport::new(RtcTransportConfig {
            ice_transport_policy: IceTransportPolicy::Relay,
            include_loopback: true,
            ..RtcTransportConfig::default()
        }) {
            Ok(_) => panic!("Relay policy must fail closed"),
            Err(e) => e,
        };
        let msg = err.to_string();
        assert!(msg.contains("Relay"), "unexpected error: {msg}");
        assert!(
            msg.contains("host candidates"),
            "error should explain fail-closed host protection: {msg}"
        );
    }

    #[test]
    fn create_offer_rejects_audio_mismatch_both_directions() {
        let t_no_audio =
            RtcPeerTransport::new(RtcTransportConfig::loopback(false)).expect("transport");
        assert!(t_no_audio.create_offer_sdp(true).is_err());
        t_no_audio.close().expect("close");

        let t_with_audio =
            RtcPeerTransport::new(RtcTransportConfig::loopback(true)).expect("transport");
        assert!(t_with_audio.create_offer_sdp(false).is_err());
        t_with_audio.close().expect("close");
    }

    #[test]
    fn interceptor_computes_rfc3550_rtt_from_sr_and_rr() {
        let ssrc = 0x1122_3344;
        let (mut ic, metrics) = make_interceptor(ssrc, 4_000_000, MIN_BITRATE, 8_000_000);
        let t0 = Instant::now();
        let ntp_time: u64 = 0x1234_5678_9abc_def0;
        let expected_lsr = (ntp_time >> 16) as u32;

        // Outbound SenderReport at t0.
        let sr = RtcSenderReport {
            ssrc,
            ntp_time,
            rtp_time: 90_000,
            packet_count: 10,
            octet_count: 12_000,
            reports: Vec::new(),
            profile_extensions: Bytes::new(),
        };
        ic.handle_write(make_tagged_rtcp(t0, vec![Box::new(sr)]))
            .expect("handle_write SR");
        let _ = ic.poll_write();

        // Inbound ReceiverReport 50ms later with DLSR = 10ms (655.36 -> 655 units).
        let t1 = t0 + Duration::from_millis(50);
        let dlsr_10ms: u32 = (65_536 * 10) / 1000;
        let rr = RtcReceiverReport {
            ssrc: 0x9999_0001,
            reports: vec![RtcReceptionReport {
                ssrc,
                fraction_lost: 16,
                total_lost: 1,
                last_sequence_number: 10,
                jitter: 5,
                last_sender_report: expected_lsr,
                delay: dlsr_10ms,
            }],
            profile_extensions: Bytes::new(),
        };
        ic.handle_read(make_tagged_rtcp(t1, vec![Box::new(rr)]))
            .expect("handle_read RR");
        let _ = ic.poll_read();

        assert!(metrics.has_remote.load(Ordering::Acquire));
        let rtt = Duration::from_nanos(metrics.rtt_nanos.load(Ordering::Acquire));
        assert!(
            rtt >= Duration::from_millis(39) && rtt <= Duration::from_millis(41),
            "expected ~40ms RFC 3550 RTT, got {rtt:?}"
        );

        // DLSR exceeding elapsed time clamps cleanly to Duration::ZERO (no underflow).
        let rr_large_dlsr = RtcReceiverReport {
            ssrc: 0x9999_0001,
            reports: vec![RtcReceptionReport {
                ssrc,
                fraction_lost: 0,
                total_lost: 0,
                last_sequence_number: 11,
                jitter: 0,
                last_sender_report: expected_lsr,
                delay: 65_536, // 1s > 50ms elapsed
            }],
            profile_extensions: Bytes::new(),
        };
        ic.handle_read(make_tagged_rtcp(t1, vec![Box::new(rr_large_dlsr)]))
            .expect("handle_read RR large DLSR");
        assert_eq!(
            Duration::from_nanos(metrics.rtt_nanos.load(Ordering::Acquire)),
            Duration::ZERO
        );
    }

    #[test]
    fn interceptor_filters_pli_fir_remb_by_ssrc_and_expires_stale_remb() {
        let video_ssrc = 0xaaaa_1111;
        let other_ssrc = 0xbbbb_2222;
        let (mut ic, metrics) = make_interceptor(video_ssrc, 6_000_000, MIN_BITRATE, 8_000_000);
        let t0 = Instant::now();

        // Non-matching PLI, FIR, and REMB must all be ignored.
        ic.handle_read(make_tagged_rtcp(
            t0,
            vec![
                Box::new(PictureLossIndication {
                    sender_ssrc: 1,
                    media_ssrc: other_ssrc,
                }),
                Box::new(FullIntraRequest {
                    sender_ssrc: 1,
                    media_ssrc: other_ssrc,
                    fir: vec![FirEntry {
                        ssrc: other_ssrc,
                        sequence_number: 1,
                    }],
                }),
                Box::new(FullIntraRequest {
                    sender_ssrc: 1,
                    media_ssrc: other_ssrc,
                    fir: Vec::new(),
                }),
                Box::new(ReceiverEstimatedMaximumBitrate {
                    sender_ssrc: 1,
                    bitrate: 900_000.0,
                    ssrcs: vec![other_ssrc],
                }),
            ],
        ))
        .expect("handle_read unrelated");
        assert!(metrics.drain_rtcp().is_empty());
        assert!(metrics.drain_estimates().is_empty());
        assert_eq!(metrics.effective_bitrate_at(6_000_000, t0), 6_000_000);

        // Matching PLI (exact + wildcard 0), FIR (entry match + empty wildcard 0), and REMB.
        ic.handle_read(make_tagged_rtcp(
            t0,
            vec![
                Box::new(PictureLossIndication {
                    sender_ssrc: 1,
                    media_ssrc: video_ssrc,
                }),
                Box::new(PictureLossIndication {
                    sender_ssrc: 1,
                    media_ssrc: 0,
                }),
                Box::new(FullIntraRequest {
                    sender_ssrc: 1,
                    media_ssrc: 0,
                    fir: vec![
                        FirEntry {
                            ssrc: other_ssrc,
                            sequence_number: 1,
                        },
                        FirEntry {
                            ssrc: video_ssrc,
                            sequence_number: 2,
                        },
                    ],
                }),
                Box::new(FullIntraRequest {
                    sender_ssrc: 1,
                    media_ssrc: 0,
                    fir: Vec::new(),
                }),
                Box::new(ReceiverEstimatedMaximumBitrate {
                    sender_ssrc: 1,
                    bitrate: 1_200_000.0,
                    ssrcs: vec![video_ssrc],
                }),
            ],
        ))
        .expect("handle_read matching");

        let fb = metrics.drain_rtcp();
        assert_eq!(
            fb,
            vec![
                RtcpFeedbackPacket::PictureLossIndication {
                    media_ssrc: video_ssrc,
                },
                RtcpFeedbackPacket::PictureLossIndication { media_ssrc: 0 },
                RtcpFeedbackPacket::FullIntraRequest {
                    media_ssrc: video_ssrc,
                },
                RtcpFeedbackPacket::FullIntraRequest { media_ssrc: 0 },
            ]
        );
        assert_eq!(metrics.drain_estimates(), vec![1_200_000]);
        assert_eq!(
            metrics.effective_bitrate_at(6_000_000, t0 + Duration::from_secs(7)),
            1_200_000
        );
        // After REMB_EXPIRY (8s), periodic expiry restores GCC target and queues an estimate notification.
        metrics.expire_remb_if_needed(6_000_000, t0 + REMB_EXPIRY);
        assert_eq!(metrics.drain_estimates(), vec![6_000_000]);
        assert_eq!(
            metrics.effective_bitrate_at(6_000_000, t0 + REMB_EXPIRY),
            6_000_000
        );
    }

    #[test]
    fn sanitize_ice_servers_filters_invalid_and_credentialless_turn() {
        let out = sanitize_ice_servers(vec![
            IceServer {
                urls: vec![
                    "stun:stun.example.com:3478".to_owned(),
                    "turn:turn.example.com:3478".to_owned(),
                    "bad://url".to_owned(),
                ],
                username: String::new(),
                credential: String::new(),
            },
            IceServer {
                urls: vec!["turn:turn.example.com:3478?transport=udp".to_owned()],
                username: "u".to_owned(),
                credential: "p".to_owned(),
            },
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].urls, vec!["stun:stun.example.com:3478"]);
        assert_eq!(
            out[1].urls,
            vec!["turn:turn.example.com:3478?transport=udp"]
        );
    }
}
