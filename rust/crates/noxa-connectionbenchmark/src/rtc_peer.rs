//! Live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`) WebRTC peer connection
//! backend for [`crate::MediaPeer`] and [`crate::MediaPeerFactory`].

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4, SocketAddrV6, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use noxa_netproto::IceServer;
use noxa_traffic::udp::TimedUdpSocket;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Attribute, Interceptor, Packet, Registry, Slot, StreamInfo, TaggedPacket};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_nack, configure_rtcp_reports,
};
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_OPUS, MediaEngine};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit, RTCIceServer,
};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtp_transceiver::RTCRtpSenderId;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RTCRtpHeaderExtensionCapability, RtpCodecKind,
};
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::statistics::StatsSelector;
use rtc::statistics::report::RTCStatsReportEntry;
use rtc::statistics::stats::ice_candidate_pair::RTCStatsIceCandidatePairState;
use tokio::sync::mpsc;

use crate::{
    BoxFuture, MediaPeer, MediaPeerFactory, PeerEvent, SelectedCandidate, SyntheticRtpPacket,
};

/// Local outbound track ID declared as slot `"mic"` in benchmark offers.
pub const BENCHMARK_TRACK_ID: &str = "connection-benchmark";
/// Local outbound stream ID for the synthetic self-echo benchmark track.
pub const BENCHMARK_STREAM_ID: &str = "synthetic-self-echo";

const OPUS_PAYLOAD_TYPE: u8 = 111;
const AUDIO_LEVEL_URI: &str = "urn:ietf:params:rtp-hdrext:ssrc-audio-level";
const UDP_RECV_BUF_SIZE: usize = 16_384;
const TIMEOUT_POLL_INTERVAL: Duration = Duration::from_millis(5);

static NEXT_BENCH_SSRC: AtomicU32 = AtomicU32::new(0x4245_0001);

fn allocate_ssrc() -> u32 {
    loop {
        let ssrc = NEXT_BENCH_SSRC.fetch_add(1, Ordering::Relaxed);
        if ssrc != 0 {
            return ssrc;
        }
    }
}

/// Trickled ICE candidate gathered by [`RtcMediaPeer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalCandidate {
    pub candidate: String,
    pub sdp_mid: String,
    pub sdp_mline_index: u16,
}

/// Configuration for [`RtcMediaPeer`] and [`RtcMediaPeerFactory`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtcMediaPeerConfig {
    /// Local UDP socket bind address (defaults to `0.0.0.0:0`).
    pub bind_addr: SocketAddr,
    /// Whether to include loopback (`127.0.0.1` / `::1`) as a host ICE
    /// candidate when bound to an unspecified address.
    pub include_loopback: bool,
    /// Optional target destination used to probe the outbound local interface
    /// when `bind_addr` is unspecified.
    pub probe_target: Option<SocketAddr>,
}

impl Default for RtcMediaPeerConfig {
    fn default() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            include_loopback: false,
            probe_target: None,
        }
    }
}

impl RtcMediaPeerConfig {
    /// Loopback-only configuration bound to `127.0.0.1:0` for local tests.
    #[must_use]
    pub fn loopback() -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            include_loopback: true,
            probe_target: None,
        }
    }

    /// Chooses bind address family and loopback configuration automatically
    /// from the dialed target `address` (preserving IPv6 for `[::1]:...` and
    /// IPv6 literals).
    #[must_use]
    pub fn for_target_address(address: &str) -> Self {
        let parsed_sock = address.parse::<SocketAddr>().ok();
        let host = if let Some(rest) = address.strip_prefix('[') {
            rest.split(']').next().unwrap_or("")
        } else if address.matches(':').count() == 1 {
            address.rsplit_once(':').map_or(address, |(h, _)| h)
        } else {
            address
        };
        let host_no_zone = host.split('%').next().unwrap_or(host);
        if let Ok(ip) = host_no_zone.parse::<IpAddr>() {
            return match ip {
                IpAddr::V6(v6) if v6.is_loopback() => Self {
                    bind_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
                    include_loopback: true,
                    probe_target: parsed_sock,
                },
                IpAddr::V6(_) => Self {
                    bind_addr: SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
                    include_loopback: false,
                    probe_target: parsed_sock,
                },
                IpAddr::V4(v4) if v4.is_loopback() => Self {
                    bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
                    include_loopback: true,
                    probe_target: parsed_sock,
                },
                IpAddr::V4(_) => Self {
                    bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                    include_loopback: false,
                    probe_target: parsed_sock,
                },
            };
        }
        if host_no_zone.eq_ignore_ascii_case("localhost") {
            Self::loopback()
        } else {
            Self::default()
        }
    }
}

/// Marks inbound RTCP packets with `DeliverToApplication` so the driver drains
/// them cleanly and interceptors remain active.
#[derive(Default)]
struct DrainRtcpInterceptor {
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for DrainRtcpInterceptor {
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

impl Interceptor for DrainRtcpInterceptor {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

fn format_host_candidate(address: IpAddr, port: u16) -> Result<String, String> {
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
    .map_err(|e| format!("building host candidate: {e}"))?;
    let json = RTCIceCandidate::from(&host)
        .to_json()
        .map_err(|e| format!("serializing host candidate: {e}"))?;
    Ok(json.candidate)
}

fn discover_local_addrs(
    bind_addr: SocketAddr,
    include_loopback: bool,
    probe_target: Option<SocketAddr>,
) -> Vec<SocketAddr> {
    let port = bind_addr.port();
    if !bind_addr.ip().is_unspecified() {
        return vec![bind_addr];
    }
    let (probe_bind, probe_dest, loopback_ip) = match bind_addr {
        SocketAddr::V4(_) => {
            let dest = match probe_target {
                Some(SocketAddr::V4(dst)) if !dst.ip().is_unspecified() => SocketAddr::V4(dst),
                _ => SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 80)),
            };
            (
                SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
                dest,
                IpAddr::V4(Ipv4Addr::LOCALHOST),
            )
        }
        SocketAddr::V6(_) => {
            let dest = match probe_target {
                Some(SocketAddr::V6(dst)) if !dst.ip().is_unspecified() => SocketAddr::V6(dst),
                _ => SocketAddr::V6(SocketAddrV6::new(
                    Ipv6Addr::new(0x2001, 0x0db8, 0, 0, 0, 0, 0, 1),
                    80,
                    0,
                    0,
                )),
            };
            (
                SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
                dest,
                IpAddr::V6(Ipv6Addr::LOCALHOST),
            )
        }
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

fn generate_ephemeral_certificate() -> Result<RTCCertificate, String> {
    let provider = rtc::crypto::default_provider()
        .map_err(|e| format!("initializing aws-lc-rs crypto provider: {e}"))?;
    let params = CertificateParams::new(vec!["noxa connection benchmark".to_owned()])
        .map_err(|e| format!("creating DTLS certificate params: {e}"))?;
    RTCCertificate::generate(
        provider.crypto(),
        rtc::crypto::SignatureScheme::EcdsaP256Sha256,
        params,
    )
    .map_err(|e| format!("generating DTLS certificate: {e}"))
}

fn inject_candidates_into_sdp(sdp: &str, candidate_lines: &[String]) -> String {
    if candidate_lines.is_empty() || sdp.contains("a=candidate:") {
        return sdp.to_owned();
    }
    let line_ending = if sdp.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(sdp.len() + candidate_lines.len() * 80);
    let mut in_media = false;
    let mut inserted = false;
    for line in sdp.split('\n') {
        let trimmed = line.strip_suffix('\r').unwrap_or(line);
        if trimmed.is_empty() && line.is_empty() {
            continue;
        }
        if trimmed.starts_with("m=") {
            if in_media && !inserted {
                for cand in candidate_lines {
                    out.push_str("a=");
                    out.push_str(cand);
                    out.push_str(line_ending);
                }
                inserted = true;
            }
            in_media = true;
        }
        out.push_str(trimmed);
        out.push_str(line_ending);
    }
    if in_media && !inserted {
        for cand in candidate_lines {
            out.push_str("a=");
            out.push_str(cand);
            out.push_str(line_ending);
        }
    }
    out
}

struct PeerState {
    pc: RTCPeerConnection,
    sender_id: RTCRtpSenderId,
    opus_pt: Option<u8>,
    local_candidates_added: bool,
}

impl PeerState {
    fn drain_writes(&mut self) -> Vec<(BytesMut, SocketAddr)> {
        let mut out = Vec::new();
        while let Some(msg) = self.pc.poll_write() {
            out.push((msg.message, msg.transport.peer_addr));
        }
        out
    }

    fn resolve_opus_pt(&mut self) -> u8 {
        if let Some(pt) = self.opus_pt {
            return pt;
        }
        let pt = self
            .pc
            .rtp_sender(self.sender_id)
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
        self.opus_pt = Some(pt);
        pt
    }
}

type LocalCandidateCallback = Arc<dyn Fn(LocalCandidate) + Send + Sync>;

struct PeerInner {
    state: Mutex<PeerState>,
    socket: RwLock<Option<TimedUdpSocket>>,
    local_addrs: Vec<SocketAddr>,
    local_candidate_lines: Vec<String>,
    ssrc: u32,
    events: mpsc::UnboundedSender<PeerEvent>,
    local_candidates: Mutex<Vec<LocalCandidate>>,
    on_local_candidate: Mutex<Option<LocalCandidateCallback>>,
    closed: AtomicBool,
}

impl PeerInner {
    fn send_datagrams(&self, datagrams: Vec<(BytesMut, SocketAddr)>) -> Result<(), String> {
        let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
        let Some(sock) = guard.as_ref() else {
            return Err("benchmark UDP socket closed".to_owned());
        };
        let mut first_err: Option<String> = None;
        for (data, to) in datagrams {
            if let Err(e) = sock.send_to(&data, to)
                && first_err.is_none()
            {
                first_err = Some(format!("udp send_to {to}: {e}"));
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

    fn emit_local_candidates(&self, candidates: Vec<LocalCandidate>) {
        if candidates.is_empty() {
            return;
        }
        let fresh: Vec<LocalCandidate> = {
            let mut stored = self
                .local_candidates
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let mut added = Vec::new();
            for c in candidates {
                if !stored.contains(&c) {
                    stored.push(c.clone());
                    added.push(c);
                }
            }
            added
        };
        if fresh.is_empty() {
            return;
        }
        let cb = self
            .on_local_candidate
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = cb {
            for c in fresh {
                cb(c);
            }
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
        self.pump_events_and_flush();
    }

    fn pump_events_and_flush(&self) {
        let mut peer_events = Vec::new();
        let mut gathered = Vec::new();
        let outbound: Vec<(BytesMut, SocketAddr)>;

        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = st.pc.poll_event() {
                match ev {
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => match state {
                        RTCPeerConnectionState::Connected => {
                            peer_events.push(PeerEvent::Connected);
                        }
                        RTCPeerConnectionState::Failed => {
                            peer_events.push(PeerEvent::Failed);
                        }
                        _ => {}
                    },
                    RTCPeerConnectionEvent::OnIceCandidateEvent(ice_ev) => {
                        if let Ok(json) = ice_ev.candidate.to_json()
                            && !json.candidate.is_empty()
                        {
                            gathered.push(LocalCandidate {
                                candidate: json.candidate,
                                sdp_mid: json.sdp_mid.unwrap_or_else(|| "0".to_owned()),
                                sdp_mline_index: json.sdp_mline_index.unwrap_or(0),
                            });
                        }
                    }
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        let is_audio = st
                            .pc
                            .rtp_receiver(init.receiver_id)
                            .is_some_and(|recv| recv.track().kind() == RtpCodecKind::Audio);
                        peer_events.push(PeerEvent::RemoteTrack {
                            is_audio,
                            track_id: init.track_id,
                        });
                    }
                    _ => {}
                }
            }

            while let Some(TaggedRTCMessage { message, .. }) = st.pc.poll_read() {
                match message {
                    RTCMessage::RtpPacket(_, pkt) => {
                        peer_events.push(PeerEvent::Rtp {
                            sequence_number: pkt.header.sequence_number,
                            timestamp: pkt.header.timestamp,
                        });
                    }
                    RTCMessage::RtcpPacket(_, _) => {
                        // Drained so RTCP interceptors stay active.
                    }
                    _ => {}
                }
            }

            outbound = st.drain_writes();
        }

        self.send_datagrams_best_effort(outbound);
        self.emit_local_candidates(gathered);
        for ev in peer_events {
            let _ = self.events.send(ev);
        }
    }

    fn ensure_local_candidates_locked(&self, st: &mut PeerState) {
        if st.local_candidates_added {
            return;
        }
        for line in &self.local_candidate_lines {
            let _ = st.pc.add_local_candidate(RTCIceCandidateInit {
                candidate: line.clone(),
                ..Default::default()
            });
        }
        let _ = st.pc.add_local_candidate(RTCIceCandidateInit::default());
        st.local_candidates_added = true;
    }
}

/// Live `rtc` 0.21.5 WebRTC peer connection implementing [`MediaPeer`].
pub struct RtcMediaPeer {
    inner: Arc<PeerInner>,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl RtcMediaPeer {
    /// Creates a live `rtc` 0.21.5 peer connection configured with bounded ICE
    /// servers and a single synthetic Opus track (`connection-benchmark`).
    pub fn new(
        ice_servers: Vec<IceServer>,
        events: mpsc::UnboundedSender<PeerEvent>,
        config: RtcMediaPeerConfig,
    ) -> Result<Self, String> {
        let socket = UdpSocket::bind(config.bind_addr)
            .map_err(|e| format!("binding benchmark UDP socket {}: {e}", config.bind_addr))?;
        let bound_addr = socket
            .local_addr()
            .map_err(|e| format!("reading benchmark UDP local addr: {e}"))?;
        let socket = TimedUdpSocket::new(socket, Duration::from_millis(5))
            .map_err(|e| format!("setting benchmark UDP read timeout: {e}"))?;

        let local_addrs =
            discover_local_addrs(bound_addr, config.include_loopback, config.probe_target);
        let mut local_candidate_lines = Vec::with_capacity(local_addrs.len());
        for addr in &local_addrs {
            local_candidate_lines.push(format_host_candidate(addr.ip(), addr.port())?);
        }

        let mut media = MediaEngine::default();
        media
            .register_codec(
                RTCRtpCodecParameters {
                    rtp_codec: RTCRtpCodec {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48_000,
                        channels: 2,
                        sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                        rtcp_feedback: vec![],
                    },
                    payload_type: OPUS_PAYLOAD_TYPE,
                },
                RtpCodecKind::Audio,
            )
            .map_err(|e| format!("registering Opus codec: {e}"))?;
        media
            .register_header_extension(
                RTCRtpHeaderExtensionCapability {
                    uri: AUDIO_LEVEL_URI.to_owned(),
                },
                RtpCodecKind::Audio,
                None,
            )
            .map_err(|e| format!("registering audio-level header extension: {e}"))?;

        let registry = Registry::new().with(Slot::from(14_000), DrainRtcpInterceptor::default());
        let registry = configure_nack(registry, &mut media);
        let registry = configure_rtcp_reports(registry);

        let certificate = generate_ephemeral_certificate()?;
        let rtc_ice = sanitize_ice_servers(ice_servers);

        let mut cfg_builder = RTCConfigurationBuilder::new().with_certificates(vec![certificate]);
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
            .map_err(|e| format!("building benchmark peer connection: {e}"))?;

        let ssrc = allocate_ssrc();
        let track = MediaStreamTrack::new(
            BENCHMARK_STREAM_ID.to_owned(),
            BENCHMARK_TRACK_ID.to_owned(),
            BENCHMARK_TRACK_ID.to_owned(),
            RtpCodecKind::Audio,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    ..Default::default()
                },
                ..Default::default()
            }],
        );
        let sender_id = pc
            .add_track(track)
            .map_err(|e| format!("adding synthetic Opus track: {e}"))?;

        let inner = Arc::new(PeerInner {
            state: Mutex::new(PeerState {
                pc,
                sender_id,
                opus_pt: None,
                local_candidates_added: false,
            }),
            socket: RwLock::new(Some(socket)),
            local_addrs,
            local_candidate_lines,
            ssrc,
            events,
            local_candidates: Mutex::new(Vec::new()),
            on_local_candidate: Mutex::new(None),
            closed: AtomicBool::new(false),
        });

        let worker = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("noxa-bench-rtc".to_owned())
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
            .map_err(|e| format!("spawning benchmark UDP driver thread: {e}"))?;

        Ok(Self {
            inner,
            driver: Mutex::new(Some(handle)),
        })
    }

    /// Returns the local UDP socket address bound by this peer.
    #[must_use]
    pub fn local_udp_addr(&self) -> Option<SocketAddr> {
        self.inner
            .socket
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|s| s.local_addr().ok())
    }

    /// Returns all locally gathered ICE candidates collected so far.
    #[must_use]
    pub fn local_candidates(&self) -> Vec<LocalCandidate> {
        self.inner
            .local_candidates
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Registers a trickle ICE callback invoked for every locally gathered
    /// candidate (replaying any candidates already gathered).
    pub fn set_on_local_candidate(&self, cb: Arc<dyn Fn(LocalCandidate) + Send + Sync>) {
        let existing = {
            let mut slot = self
                .inner
                .on_local_candidate
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *slot = Some(Arc::clone(&cb));
            self.inner
                .local_candidates
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        for c in existing {
            cb(c);
        }
    }

    fn close_sync(&self) {
        let handle = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take();
        close_peer_inner(&self.inner, handle);
    }
}

fn close_peer_inner(inner: &PeerInner, handle: Option<JoinHandle<()>>) {
    if inner.closed.swap(true, Ordering::SeqCst) {
        return;
    }
    *inner
        .on_local_candidate
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = None;
    let outbound = {
        let mut st = inner.state.lock().unwrap_or_else(|e| e.into_inner());
        let _ = st.pc.close();
        st.drain_writes()
    };
    inner.send_datagrams_best_effort(outbound);
    let _ = inner
        .socket
        .write()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    if let Some(handle) = handle
        && handle.thread().id() != thread::current().id()
    {
        let _ = handle.join();
    }
}

impl Drop for RtcMediaPeer {
    fn drop(&mut self) {
        self.close_sync();
    }
}

impl MediaPeer for RtcMediaPeer {
    fn track_id(&self) -> String {
        BENCHMARK_TRACK_ID.to_owned()
    }

    fn create_offer(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err("peer connection closed".to_owned());
            }
            let sdp = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                self.inner.ensure_local_candidates_locked(&mut st);
                let offer = st
                    .pc
                    .create_offer(None)
                    .map_err(|e| format!("creating benchmark offer: {e}"))?;
                st.pc
                    .set_local_description(Instant::now(), offer)
                    .map_err(|e| format!("setting local benchmark offer: {e}"))?;
                let local_sdp = st
                    .pc
                    .local_description()
                    .map(|d| d.sdp)
                    .ok_or_else(|| "missing local offer description".to_owned())?;
                inject_candidates_into_sdp(&local_sdp, &self.inner.local_candidate_lines)
            };
            self.inner.pump_events_and_flush();
            Ok(sdp)
        })
    }

    fn set_remote_answer(&self, sdp: String) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err("peer connection closed".to_owned());
            }
            let answer = RTCSessionDescription::answer(sdp)
                .map_err(|e| format!("parsing remote answer: {e}"))?;
            {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pc
                    .set_remote_description(Instant::now(), answer)
                    .map_err(|e| format!("setting remote answer: {e}"))?;
                st.opus_pt = None;
            }
            self.inner.pump_events_and_flush();
            Ok(())
        })
    }

    fn add_ice_candidate(
        &self,
        candidate: String,
        sdp_mid: String,
        sdp_mline_index: u16,
    ) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err("peer connection closed".to_owned());
            }
            let candidate = candidate
                .strip_prefix("a=")
                .unwrap_or(&candidate)
                .to_owned();
            let init = RTCIceCandidateInit {
                candidate,
                sdp_mid: Some(sdp_mid),
                sdp_mline_index: Some(sdp_mline_index),
                ..Default::default()
            };
            {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pc
                    .add_remote_candidate(init)
                    .map_err(|e| format!("adding remote ICE candidate: {e}"))?;
            }
            self.inner.pump_events_and_flush();
            Ok(())
        })
    }

    fn handle_remote_offer(&self, sdp: String) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err("peer connection closed".to_owned());
            }
            let offer = RTCSessionDescription::offer(sdp)
                .map_err(|e| format!("parsing remote offer: {e}"))?;
            let answer_sdp = {
                let now = Instant::now();
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pc
                    .set_remote_description(now, offer)
                    .map_err(|e| format!("setting remote offer: {e}"))?;
                self.inner.ensure_local_candidates_locked(&mut st);
                let answer = st
                    .pc
                    .create_answer(None)
                    .map_err(|e| format!("creating renegotiation answer: {e}"))?;
                st.pc
                    .set_local_description(now, answer)
                    .map_err(|e| format!("setting local renegotiation answer: {e}"))?;
                st.opus_pt = None;
                let local_sdp = st
                    .pc
                    .local_description()
                    .map(|d| d.sdp)
                    .ok_or_else(|| "missing local answer description".to_owned())?;
                inject_candidates_into_sdp(&local_sdp, &self.inner.local_candidate_lines)
            };
            self.inner.pump_events_and_flush();
            Ok(answer_sdp)
        })
    }

    fn write_rtp(&self, packet: SyntheticRtpPacket) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            if self.inner.closed.load(Ordering::Acquire) {
                return Err("peer connection closed".to_owned());
            }
            let outbound = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                let pt = st.resolve_opus_pt();
                let rtc_pkt = rtc::rtp::Packet {
                    header: rtc::rtp::header::Header {
                        version: 2,
                        padding: false,
                        extension: false,
                        marker: false,
                        payload_type: pt,
                        sequence_number: packet.sequence_number,
                        timestamp: packet.timestamp,
                        ssrc: self.inner.ssrc,
                        csrc: Vec::new(),
                        extension_profile: 0,
                        extensions: Vec::new(),
                        extensions_padding: 0,
                    },
                    payload: Bytes::from(packet.payload),
                };
                let sender_id = st.sender_id;
                if let Some(mut sender) = st.pc.rtp_sender(sender_id) {
                    sender
                        .write_rtp(Instant::now(), rtc_pkt)
                        .map_err(|e| format!("writing benchmark RTP: {e}"))?;
                } else {
                    return Err("benchmark RTP sender unavailable".to_owned());
                }
                st.drain_writes()
            };
            self.inner.send_datagrams(outbound)
        })
    }

    fn selected_candidate(&self) -> BoxFuture<'_, Option<SelectedCandidate>> {
        Box::pin(async move {
            let report = {
                let mut st = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
                st.pc.get_stats(Instant::now(), StatsSelector::None)
            };
            let mut remote_candidates: HashMap<String, (String, String)> = HashMap::new();
            let mut nominated_remote_id: Option<String> = None;
            let mut fallback_remote_id: Option<String> = None;

            for entry in report.iter() {
                match entry {
                    RTCStatsReportEntry::RemoteCandidate(cand) => {
                        remote_candidates.insert(
                            cand.stats.id.clone(),
                            (
                                cand.protocol.to_ascii_lowercase(),
                                cand.candidate_type.to_string(),
                            ),
                        );
                    }
                    RTCStatsReportEntry::IceCandidatePair(pair)
                        if pair.state == RTCStatsIceCandidatePairState::Succeeded =>
                    {
                        if pair.nominated {
                            nominated_remote_id = Some(pair.remote_candidate_id.clone());
                        } else if fallback_remote_id.is_none()
                            && (pair.responses_received > 0 || pair.bytes_received > 0)
                        {
                            fallback_remote_id = Some(pair.remote_candidate_id.clone());
                        }
                    }
                    _ => {}
                }
            }

            let target_id = nominated_remote_id.or(fallback_remote_id)?;
            let (protocol, candidate_type) = remote_candidates.get(&target_id)?;
            Some(SelectedCandidate {
                protocol: protocol.clone(),
                candidate_type: candidate_type.clone(),
            })
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        let inner = Arc::clone(&self.inner);
        let handle = self.driver.lock().unwrap_or_else(|e| e.into_inner()).take();
        Box::pin(async move {
            let _ = tokio::task::spawn_blocking(move || {
                close_peer_inner(&inner, handle);
            })
            .await;
        })
    }
}

/// [`MediaPeerFactory`] backed by live `rtc` 0.21.5 [`RtcMediaPeer`] instances.
#[derive(Debug, Clone, Default)]
pub struct RtcMediaPeerFactory {
    config: RtcMediaPeerConfig,
}

impl RtcMediaPeerFactory {
    /// Creates a factory with default host UDP settings (`0.0.0.0:0`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a factory with explicit [`RtcMediaPeerConfig`].
    #[must_use]
    pub fn with_config(config: RtcMediaPeerConfig) -> Self {
        Self { config }
    }

    /// Creates a loopback-only factory (`127.0.0.1:0`) for local tests.
    #[must_use]
    pub fn loopback() -> Self {
        Self {
            config: RtcMediaPeerConfig::loopback(),
        }
    }

    /// Chooses loopback or default UDP configuration based on target `address`.
    #[must_use]
    pub fn for_address(address: &str) -> Self {
        Self {
            config: RtcMediaPeerConfig::for_target_address(address),
        }
    }
}

impl MediaPeerFactory for RtcMediaPeerFactory {
    fn create_peer(
        &self,
        ice_servers: Vec<IceServer>,
        events: mpsc::UnboundedSender<PeerEvent>,
    ) -> BoxFuture<'_, Result<Arc<dyn MediaPeer>, String>> {
        let config = self.config.clone();
        Box::pin(async move {
            let peer = RtcMediaPeer::new(ice_servers, events, config)?;
            Ok(Arc::new(peer) as Arc<dyn MediaPeer>)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn for_target_address_preserves_ipv6_family() {
        let v6_lo = RtcMediaPeerConfig::for_target_address("[::1]:4433");
        assert_eq!(
            v6_lo.bind_addr,
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0)
        );
        assert!(v6_lo.include_loopback);
        assert_eq!(v6_lo.probe_target, "[::1]:4433".parse().ok());

        let v6_remote = RtcMediaPeerConfig::for_target_address("[2001:db8::1]:4433");
        assert_eq!(
            v6_remote.bind_addr,
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0)
        );
        assert!(!v6_remote.include_loopback);
        assert_eq!(v6_remote.probe_target, "[2001:db8::1]:4433".parse().ok());

        let v4_lo = RtcMediaPeerConfig::for_target_address("127.0.0.1:4433");
        assert_eq!(
            v4_lo.bind_addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)
        );
        assert!(v4_lo.include_loopback);

        let v4_remote = RtcMediaPeerConfig::for_target_address("198.51.100.10:4433");
        assert_eq!(
            v4_remote.bind_addr,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0)
        );
        assert!(!v4_remote.include_loopback);
    }

    #[test]
    fn discover_local_addrs_never_substitutes_loopback_when_disabled() {
        let v4 = discover_local_addrs(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 5000),
            false,
            None,
        );
        assert!(v4.iter().all(|a| !a.ip().is_loopback()));

        let v6 = discover_local_addrs(
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 5000),
            false,
            None,
        );
        assert!(v6.iter().all(|a| !a.ip().is_loopback() && a.is_ipv6()));
    }

    #[test]
    fn sanitize_ice_servers_drops_malformed_and_credentialless_turn() {
        let out = sanitize_ice_servers(vec![
            IceServer {
                urls: vec![
                    "stun:stun.example.com:3478".to_owned(),
                    "turn:turn.example.com:3478?transport=udp".to_owned(),
                    "not-a-valid-ice-url".to_owned(),
                ],
                username: String::new(),
                credential: String::new(),
            },
            IceServer {
                urls: vec!["turns:turn.example.com:5349?transport=tcp".to_owned()],
                username: "user".to_owned(),
                credential: "pass".to_owned(),
            },
            IceServer {
                urls: vec!["turn:turn.example.com:3478".to_owned()],
                username: "only-user".to_owned(),
                credential: String::new(),
            },
        ]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].urls, vec!["stun:stun.example.com:3478"]);
        assert_eq!(
            out[1].urls,
            vec!["turns:turn.example.com:5349?transport=tcp"]
        );
    }
}
