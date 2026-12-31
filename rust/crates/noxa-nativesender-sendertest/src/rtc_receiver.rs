//! Live `rtc` 0.21.5 (`crypto-aws-lc-rs`, zero `ring`) loopback WebRTC
//! receiver PeerConnection for end-to-end verification of
//! [`noxa_nativesender::Sender`] + [`noxa_nativesender::RtcPeerTransport`].

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::BytesMut;
use noxa_nativesender::{
    AUDIO_RATE, CLOCK_RATE, Error as SenderError, H264_FMTP, IceCandidate, OPUS_FMTP, PEER_NATIVE,
    PeerConnectionState, RtpHeader, RtpPacket, Sender, Signaling, WebRtcAnswer, WebRtcOffer,
};
use noxa_traffic::udp::TimedUdpSocket;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Attribute, Interceptor, Packet, Registry, Slot, StreamInfo, TaggedPacket};
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_nack, configure_rtcp_reports, configure_twcc,
};
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_RTX, MediaEngine,
};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::RTCPeerConnectionState;
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtcp::payload_feedbacks::full_intra_request::{FirEntry, FullIntraRequest};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtcp::payload_feedbacks::receiver_estimated_maximum_bitrate::ReceiverEstimatedMaximumBitrate;
use rtc::rtp_transceiver::RTCRtpReceiverId;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind,
};
use rtc::sansio::Protocol;
use rtc::shared::error::Error as RtcError;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};

use crate::H264Depacketizer;

const H264_PAYLOAD_TYPE: u8 = 102;
const H264_RTX_PAYLOAD_TYPE: u8 = 103;
const OPUS_PAYLOAD_TYPE: u8 = 111;
const UDP_RECV_BUF_SIZE: usize = 16_384;
const TIMEOUT_POLL_INTERVAL: Duration = Duration::from_millis(5);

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

fn format_host_candidate(addr: SocketAddr) -> Result<String, String> {
    let host = CandidateHostConfig {
        base_config: CandidateConfig {
            network: "udp".to_owned(),
            address: addr.ip().to_string(),
            port: addr.port(),
            component: 1,
            ..Default::default()
        },
        ..Default::default()
    }
    .new_candidate_host()
    .map_err(|e| format!("building loopback host candidate: {e}"))?;
    let json = RTCIceCandidate::from(&host)
        .to_json()
        .map_err(|e| format!("serializing loopback host candidate: {e}"))?;
    Ok(json.candidate)
}

fn generate_ephemeral_certificate() -> Result<RTCCertificate, String> {
    let provider = rtc::crypto::default_provider()
        .map_err(|e| format!("initializing aws-lc-rs provider: {e}"))?;
    let params = CertificateParams::new(vec!["noxa sendertest loopback".to_owned()])
        .map_err(|e| format!("creating DTLS certificate params: {e}"))?;
    RTCCertificate::generate(
        provider.crypto(),
        rtc::crypto::SignatureScheme::EcdsaP256Sha256,
        params,
    )
    .map_err(|e| format!("generating DTLS certificate: {e}"))
}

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

struct RtcPeerState {
    pc: RTCPeerConnection,
    connection_state: PeerConnectionState,
    remote_description_set: bool,
    pending_remote_candidates: Vec<RTCIceCandidateInit>,
    local_candidate_added: bool,
    receiver_is_audio: HashMap<RTCRtpReceiverId, bool>,
    ssrc_is_audio: HashMap<u32, bool>,
    track_is_audio: HashMap<String, bool>,
    video_receiver_id: Option<RTCRtpReceiverId>,
}

impl RtcPeerState {
    fn drain_writes(&mut self) -> Vec<(BytesMut, SocketAddr)> {
        let mut out = Vec::new();
        while let Some(msg) = self.pc.poll_write() {
            out.push((msg.message, msg.transport.peer_addr));
        }
        out
    }
}

struct MediaQueues {
    offers: Vec<WebRtcOffer>,
    candidates_before_offer: Vec<String>,
    unsent_candidates: Vec<IceCandidate>,
    sender: Option<Weak<Sender>>,
    depacketizer: H264Depacketizer,
    current_frame: Vec<u8>,
    frames: VecDeque<Vec<u8>>,
    audio: VecDeque<RtpPacket>,
    observed_ssrc: Option<u32>,
    depacketize_errors: Vec<String>,
    connected: bool,
    closed: bool,
}

struct LoopbackInner {
    pc: Mutex<RtcPeerState>,
    socket: RwLock<Option<TimedUdpSocket>>,
    local_addr: SocketAddr,
    local_candidate_line: String,
    queues: Mutex<MediaQueues>,
    notify: Condvar,
    closed: AtomicBool,
}

impl LoopbackInner {
    fn send_datagrams(&self, datagrams: Vec<(BytesMut, SocketAddr)>) -> Result<(), String> {
        let guard = self.socket.read().unwrap_or_else(|e| e.into_inner());
        let Some(sock) = guard.as_ref() else {
            return Err("loopback receiver UDP socket closed".to_owned());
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

    fn emit_local_candidate(&self, candidate: IceCandidate) {
        let sender = {
            let mut q = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            match q.sender.as_ref().and_then(Weak::upgrade) {
                Some(s) => Some(s),
                None => {
                    q.unsent_candidates.push(candidate.clone());
                    None
                }
            }
        };
        if let Some(s) = sender {
            let _ = s.add_candidate(candidate);
        }
    }

    fn handle_datagram(&self, data: &[u8], from: SocketAddr) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        {
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            let _ = st.pc.handle_read(TaggedBytesMut {
                now: Instant::now(),
                transport: TransportContext {
                    local_addr: self.local_addr,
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
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            if st.pc.poll_timeout().is_some_and(|at| at <= now) {
                let _ = st.pc.handle_timeout(now);
            }
        }
        self.pump_events_and_flush();
    }

    fn pump_events_and_flush(&self) {
        let mut newly_connected = false;
        let mut new_video_ssrc: Option<u32> = None;
        let mut audio_packets = Vec::new();
        let mut video_packets = Vec::new();
        let mut local_cands = Vec::new();
        let outbound: Vec<(BytesMut, SocketAddr)>;

        {
            let mut st = self.pc.lock().unwrap_or_else(|e| e.into_inner());
            while let Some(ev) = st.pc.poll_event() {
                match ev {
                    RTCPeerConnectionEvent::OnConnectionStateChangeEvent(s) => {
                        let mapped = map_connection_state(s);
                        st.connection_state = mapped;
                        if mapped == PeerConnectionState::Connected {
                            newly_connected = true;
                        }
                    }
                    RTCPeerConnectionEvent::OnIceCandidateEvent(ice_ev) => {
                        if let Ok(json) = ice_ev.candidate.to_json()
                            && !json.candidate.is_empty()
                        {
                            local_cands.push(IceCandidate {
                                candidate: json.candidate,
                                sdp_mid: json.sdp_mid.unwrap_or_else(|| "0".to_owned()),
                                sdp_mline_index: json.sdp_mline_index.unwrap_or(0),
                                peer: PEER_NATIVE.to_owned(),
                            });
                        }
                    }
                    RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                        let is_audio = st
                            .pc
                            .rtp_receiver(init.receiver_id)
                            .is_some_and(|r| r.track().kind() == RtpCodecKind::Audio);
                        st.receiver_is_audio.insert(init.receiver_id, is_audio);
                        st.ssrc_is_audio.insert(init.ssrc, is_audio);
                        st.track_is_audio.insert(init.track_id, is_audio);
                        if !is_audio {
                            st.video_receiver_id = Some(init.receiver_id);
                            new_video_ssrc = Some(init.ssrc);
                        }
                    }
                    _ => {}
                }
            }

            while let Some(TaggedRTCMessage { message, .. }) = st.pc.poll_read() {
                if let RTCMessage::RtpPacket(track_id, pkt) = message {
                    let is_audio = st
                        .ssrc_is_audio
                        .get(&pkt.header.ssrc)
                        .copied()
                        .or_else(|| st.track_is_audio.get(&track_id).copied())
                        .unwrap_or(pkt.header.payload_type == OPUS_PAYLOAD_TYPE);
                    let converted = RtpPacket {
                        header: RtpHeader {
                            version: pkt.header.version,
                            marker: pkt.header.marker,
                            payload_type: pkt.header.payload_type,
                            sequence_number: pkt.header.sequence_number,
                            timestamp: pkt.header.timestamp,
                            ssrc: pkt.header.ssrc,
                        },
                        payload: pkt.payload.to_vec(),
                    };
                    if is_audio {
                        audio_packets.push(converted);
                    } else {
                        video_packets.push(converted);
                    }
                }
            }

            outbound = st.drain_writes();
        }

        self.send_datagrams_best_effort(outbound);

        for cand in local_cands {
            self.emit_local_candidate(cand);
        }

        if newly_connected
            || new_video_ssrc.is_some()
            || !audio_packets.is_empty()
            || !video_packets.is_empty()
        {
            let mut q = self.queues.lock().unwrap_or_else(|e| e.into_inner());
            if newly_connected {
                q.connected = true;
            }
            if let Some(ssrc) = new_video_ssrc
                && q.observed_ssrc.is_none()
            {
                q.observed_ssrc = Some(ssrc);
            }
            for pkt in audio_packets {
                q.audio.push_back(pkt);
            }
            for pkt in video_packets {
                if q.observed_ssrc.is_none() {
                    q.observed_ssrc = Some(pkt.header.ssrc);
                }
                match q.depacketizer.unmarshal(&pkt.payload) {
                    Ok(data) => {
                        q.current_frame.extend_from_slice(&data);
                        if pkt.header.marker {
                            let frame = std::mem::take(&mut q.current_frame);
                            q.frames.push_back(frame);
                        }
                    }
                    Err(e) => {
                        q.depacketize_errors.push(e.to_string());
                    }
                }
            }
            self.notify.notify_all();
        }
    }
}

/// Live `rtc` 0.21.5 loopback SFU stand-in implementing [`Signaling`].
///
/// Completes real UDP ICE + DTLS + SRTP + SRTCP handshakes against
/// [`noxa_nativesender::RtcPeerTransport`], depacketizes received H.264 RTP
/// packets into Annex-B access units, collects Opus RTP packets, and sends
/// real encrypted RTCP feedback (PLI, FIR, REMB).
pub struct RtcLoopbackReceiver {
    inner: Arc<LoopbackInner>,
    driver: Mutex<Option<JoinHandle<()>>>,
}

impl RtcLoopbackReceiver {
    /// Creates a live loopback `rtc` receiver bound to `127.0.0.1:0`.
    pub fn new() -> Result<Self, String> {
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .map_err(|e| format!("binding loopback receiver UDP socket: {e}"))?;
        let local_addr = socket
            .local_addr()
            .map_err(|e| format!("reading loopback receiver UDP addr: {e}"))?;
        let socket = TimedUdpSocket::new(socket, Duration::from_millis(5))
            .map_err(|e| format!("setting loopback receiver read timeout: {e}"))?;
        let local_candidate_line = format_host_candidate(local_addr)?;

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
            .map_err(|e| format!("registering H.264 codec: {e}"))?;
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
            .map_err(|e| format!("registering RTX codec: {e}"))?;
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
            .map_err(|e| format!("registering Opus codec: {e}"))?;

        let registry = Registry::new().with(Slot::from(14_000), DeliverRtcp::default());
        let registry = configure_nack(registry, &mut media);
        let registry = configure_twcc(registry, &mut media)
            .map_err(|e| format!("configuring TWCC interceptor: {e}"))?;
        let registry = configure_rtcp_reports(registry);

        let certificate = generate_ephemeral_certificate()?;
        let cfg = RTCConfigurationBuilder::new()
            .with_certificates(vec![certificate])
            .build();
        let pc = RTCPeerConnectionBuilder::new()
            .with_configuration(cfg)
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_multicast_dns_mode(MulticastDnsMode::Disabled)
                    .build(),
            )
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .build(Instant::now())
            .map_err(|e| format!("building loopback receiver peer connection: {e}"))?;

        let inner = Arc::new(LoopbackInner {
            pc: Mutex::new(RtcPeerState {
                pc,
                connection_state: PeerConnectionState::New,
                remote_description_set: false,
                pending_remote_candidates: Vec::new(),
                local_candidate_added: false,
                receiver_is_audio: HashMap::new(),
                ssrc_is_audio: HashMap::new(),
                track_is_audio: HashMap::new(),
                video_receiver_id: None,
            }),
            socket: RwLock::new(Some(socket)),
            local_addr,
            local_candidate_line,
            queues: Mutex::new(MediaQueues {
                offers: Vec::new(),
                candidates_before_offer: Vec::new(),
                unsent_candidates: Vec::new(),
                sender: None,
                depacketizer: H264Depacketizer::default(),
                current_frame: Vec::new(),
                frames: VecDeque::new(),
                audio: VecDeque::new(),
                observed_ssrc: None,
                depacketize_errors: Vec::new(),
                connected: false,
                closed: false,
            }),
            notify: Condvar::new(),
            closed: AtomicBool::new(false),
        });

        let worker = Arc::clone(&inner);
        let handle = thread::Builder::new()
            .name("noxa-sendertest-rtc".to_owned())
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
            .map_err(|e| format!("spawning loopback receiver UDP thread: {e}"))?;

        Ok(Self {
            inner,
            driver: Mutex::new(Some(handle)),
        })
    }

    /// Connects the receiver's buffered loopback ICE candidates to `sender`
    /// using a weak reference (preventing `Arc` cycles).
    pub fn set_sender(&self, sender: &Arc<Sender>) {
        let unsent = {
            let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
            q.sender = Some(Arc::downgrade(sender));
            std::mem::take(&mut q.unsent_candidates)
        };
        for cand in unsent {
            let _ = sender.add_candidate(cand);
        }
    }

    /// Returns the first native offer received.
    #[must_use]
    pub fn offer0(&self) -> Option<WebRtcOffer> {
        self.inner
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .offers
            .first()
            .cloned()
    }

    /// Returns any candidates that arrived before a remote offer was set.
    #[must_use]
    pub fn candidates_before_offer(&self) -> Vec<String> {
        self.inner
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .candidates_before_offer
            .clone()
    }

    /// Returns any H.264 depacketization errors observed on incoming RTP.
    #[must_use]
    pub fn depacketize_errors(&self) -> Vec<String> {
        self.inner
            .queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .depacketize_errors
            .clone()
    }

    /// Current peer connection state.
    #[must_use]
    pub fn connection_state(&self) -> PeerConnectionState {
        self.inner
            .pc
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .connection_state
    }

    /// Waits up to `timeout` for the ICE/DTLS connection to reach `Connected`.
    pub fn wait_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
        while !q.connected && !q.closed {
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self
                .inner
                .notify
                .wait_timeout(q, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
        }
        q.connected
    }

    /// Waits up to `timeout` for the first video track SSRC to be observed.
    pub fn wait_ssrc(&self, timeout: Duration) -> Option<u32> {
        let deadline = Instant::now() + timeout;
        let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
        while q.observed_ssrc.is_none() && !q.closed {
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .inner
                .notify
                .wait_timeout(q, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
        }
        q.observed_ssrc
    }

    /// Waits up to `timeout` for the next reassembled video Annex-B frame.
    pub fn recv_frame_timeout(&self, timeout: Duration) -> Option<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(frame) = q.frames.pop_front() {
                return Some(frame);
            }
            if q.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .inner
                .notify
                .wait_timeout(q, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
        }
    }

    /// Waits up to `timeout` for the next received audio RTP packet.
    pub fn recv_audio_timeout(&self, timeout: Duration) -> Option<RtpPacket> {
        let deadline = Instant::now() + timeout;
        let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(pkt) = q.audio.pop_front() {
                return Some(pkt);
            }
            if q.closed {
                return None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (next, _) = self
                .inner
                .notify
                .wait_timeout(q, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            q = next;
        }
    }

    /// Sends a real encrypted SRTCP Picture Loss Indication (PLI) for `media_ssrc`.
    pub fn write_rtcp_pli(&self, media_ssrc: u32) -> Result<(), String> {
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let recv_id = st
                .video_receiver_id
                .or_else(|| st.pc.get_receivers().next())
                .ok_or_else(|| "no video receiver available for PLI".to_owned())?;
            let mut recv = st
                .pc
                .rtp_receiver(recv_id)
                .ok_or_else(|| "video receiver unavailable".to_owned())?;
            recv.write_rtcp(
                Instant::now(),
                vec![Box::new(PictureLossIndication {
                    sender_ssrc: 0,
                    media_ssrc,
                })],
            )
            .map_err(|e| format!("writing PLI: {e}"))?;
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound)
    }

    /// Sends a real encrypted SRTCP Full Intra Request (FIR) for `media_ssrc`.
    pub fn write_rtcp_fir(&self, media_ssrc: u32, seq_nr: u8) -> Result<(), String> {
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let recv_id = st
                .video_receiver_id
                .or_else(|| st.pc.get_receivers().next())
                .ok_or_else(|| "no video receiver available for FIR".to_owned())?;
            let mut recv = st
                .pc
                .rtp_receiver(recv_id)
                .ok_or_else(|| "video receiver unavailable".to_owned())?;
            recv.write_rtcp(
                Instant::now(),
                vec![Box::new(FullIntraRequest {
                    sender_ssrc: 0,
                    media_ssrc,
                    fir: vec![FirEntry {
                        ssrc: media_ssrc,
                        sequence_number: seq_nr,
                    }],
                })],
            )
            .map_err(|e| format!("writing FIR: {e}"))?;
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound)
    }

    /// Sends a real encrypted SRTCP REMB feedback packet capping bitrate at `bitrate_bps`.
    pub fn write_rtcp_remb(&self, media_ssrc: u32, bitrate_bps: f32) -> Result<(), String> {
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            let recv_id = st
                .video_receiver_id
                .or_else(|| st.pc.get_receivers().next())
                .ok_or_else(|| "no video receiver available for REMB".to_owned())?;
            let mut recv = st
                .pc
                .rtp_receiver(recv_id)
                .ok_or_else(|| "video receiver unavailable".to_owned())?;
            recv.write_rtcp(
                Instant::now(),
                vec![Box::new(ReceiverEstimatedMaximumBitrate {
                    sender_ssrc: 0,
                    bitrate: bitrate_bps,
                    ssrcs: vec![media_ssrc],
                })],
            )
            .map_err(|e| format!("writing REMB: {e}"))?;
            st.drain_writes()
        };
        self.inner.send_datagrams(outbound)
    }

    /// Closes the loopback receiver, stops its UDP driver thread, and wakes
    /// any waiting callers.
    pub fn close(&self) {
        if self.inner.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        {
            let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            q.sender = None;
            self.inner.notify.notify_all();
        }
        let outbound = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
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

impl Drop for RtcLoopbackReceiver {
    fn drop(&mut self) {
        self.close();
    }
}

impl Signaling for RtcLoopbackReceiver {
    fn offer(&self, offer: WebRtcOffer) -> Result<WebRtcAnswer, SenderError> {
        {
            let mut q = self.inner.queues.lock().unwrap_or_else(|e| e.into_inner());
            q.offers.push(offer.clone());
        }
        let rtc_offer = RTCSessionDescription::offer(offer.sdp)
            .map_err(|e| SenderError::Signaling(format!("parsing offer SDP: {e}")))?;

        let answer_sdp = {
            let now = Instant::now();
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            st.pc
                .set_remote_description(now, rtc_offer)
                .map_err(|e| SenderError::Signaling(format!("setting remote offer: {e}")))?;
            st.remote_description_set = true;

            let pending = std::mem::take(&mut st.pending_remote_candidates);
            for init in pending {
                st.pc.add_remote_candidate(init).map_err(|e| {
                    SenderError::Signaling(format!("adding buffered remote candidate: {e}"))
                })?;
            }

            if !st.local_candidate_added {
                let _ = st.pc.add_local_candidate(RTCIceCandidateInit {
                    candidate: self.inner.local_candidate_line.clone(),
                    ..Default::default()
                });
                let _ = st.pc.add_local_candidate(RTCIceCandidateInit::default());
                st.local_candidate_added = true;
            }
            let answer = st
                .pc
                .create_answer(None)
                .map_err(|e| SenderError::Signaling(format!("creating answer: {e}")))?;
            let wire_sdp = answer.sdp.clone();
            st.pc
                .set_local_description(now, answer)
                .map_err(|e| SenderError::Signaling(format!("setting local answer: {e}")))?;
            wire_sdp
        };

        self.inner.pump_events_and_flush();
        Ok(WebRtcAnswer {
            sdp: answer_sdp,
            peer: PEER_NATIVE.to_owned(),
        })
    }

    fn candidate(&self, c: IceCandidate) -> Result<(), SenderError> {
        if c.peer != PEER_NATIVE {
            return Err(SenderError::Signaling(
                "candidate without native peer tag".to_owned(),
            ));
        }
        let stripped = c
            .candidate
            .strip_prefix("a=")
            .unwrap_or(&c.candidate)
            .to_owned();
        let init = RTCIceCandidateInit {
            candidate: stripped,
            sdp_mid: Some(c.sdp_mid),
            sdp_mline_index: Some(c.sdp_mline_index),
            ..Default::default()
        };
        let buffered = {
            let mut st = self.inner.pc.lock().unwrap_or_else(|e| e.into_inner());
            if !st.remote_description_set {
                st.pending_remote_candidates.push(init);
                true
            } else {
                st.pc
                    .add_remote_candidate(init)
                    .map_err(|e| SenderError::Signaling(format!("adding remote candidate: {e}")))?;
                false
            }
        };
        if buffered {
            self.inner
                .queues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .candidates_before_offer
                .push(c.candidate);
            return Ok(());
        }
        self.inner.pump_events_and_flush();
        Ok(())
    }
}
