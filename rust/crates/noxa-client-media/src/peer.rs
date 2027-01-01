//! One peer connection with its sockets and relays. Everything here runs on
//! the task that owns the session; only the socket and relay readers are
//! separate tasks, and they post to one queue.

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use noxa_framecrypt::{Codec, DropReason};
use noxa_mediacc_gcc::{NoOpPacer, SendSideBwe, SendSideBweConfig};
use noxa_nativesender::H264Payloader;
use noxa_netproto::IceServer;
use rtc::data_channel::RTCDataChannelId;
use rtc::ice::candidate::candidate_relay::CandidateRelayConfig;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Registry, Slot as Layer};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::{
    configure_nack, configure_rtcp_reports, configure_simulcast_extension_headers, configure_twcc,
};
use rtc::peer_connection::configuration::media_engine::{
    MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_RTX, MIME_TYPE_VP8, MediaEngine,
};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::configuration::{
    RTCBundlePolicy, RTCConfigurationBuilder, RTCIceTransportPolicy, RTCOfferOptions,
};
use rtc::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::RTCMessage;
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::state::{RTCIceConnectionState, RTCPeerConnectionState};
use rtc::peer_connection::transport::{
    CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit,
    RTCIceCandidateType, RTCIceServer,
};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp::codec::vp8::Vp8Payloader;
use rtc::rtp::packetizer::Payloader;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters,
    RTCRtpEncodingParameters, RTCRtpHeaderExtensionCapability, RTCRtpRtxParameters, RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpReceiverId, RTCRtpSenderId, RTCRtpTransceiverId};
use rtc::sansio::Protocol;
use rtc::sdp::extmap::AUDIO_LEVEL_URI;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use rtc::statistics::report::RTCStatsReportEntry;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::task::AbortHandle;

use crate::crypto::{MediaCrypto, Slot};
use crate::gcc::{Feedback, Gcc};
use crate::stats::Meter;
use crate::turn::{self, Relay, RelayEvent};
use crate::video::{Assembler, is_keyframe};
use crate::{EncodedFrame, ReceivedFrame, SendDrop, TransportStats};

const MTU: u16 = 1200;
/// Repeat interval of keyframe requests while a picture is frozen.
const PLI_INTERVAL: Duration = Duration::from_millis(500);
/// How often a request is repeated while nothing arrives at all.
const PLI_REPEATS: u8 = 20;
const REMB_EXPIRY: Duration = Duration::from_secs(8);
const RELAY_RETRY_MAX: Duration = Duration::from_secs(30);
const MIN_BITRATE: i64 = 100_000;
/// Enough for a share to start in 1080p.
pub(crate) const START_BITRATE: i64 = 2_500_000;
const MAX_BITRATE: i64 = 10_000_000;
const H264_FMTP: &str = "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f";

/// A message of a socket or relay task, for the peer it belongs to.
pub(crate) struct NetMsg {
    pub(crate) peer: u64,
    source: Source,
}

enum Source {
    /// Index in `Peer::hosts`, sender, datagram.
    Host(usize, SocketAddr, BytesMut),
    Relay(u64, RelayEvent),
}

pub(crate) enum PeerEvent {
    /// The combined ICE and DTLS state.
    State(ConnectionState),
    /// A candidate that is not in the description that was already sent.
    Candidate(RTCIceCandidateInit),
    Frame(ReceivedFrame),
    KeyframeNeeded(Slot),
    /// See [`Peer::target_bitrate`].
    TargetBitrate,
    ChannelOpen,
    ChannelText(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    New,
    Connecting,
    Connected,
    Disconnected,
    Failed,
}

struct Host {
    v4: bool,
    /// The address of our candidate; datagrams of any interface count as it.
    local: SocketAddr,
    socket: Arc<UdpSocket>,
    reader: AbortHandle,
}

struct Send {
    sender: RTCRtpSenderId,
    track_id: String,
    ssrc: u32,
    sequence: u16,
    active: bool,
    h264: H264Payloader,
    vp8: Vp8Payloader,
}

/// Reception state of one remote track, reset when its publication changes.
struct Receive {
    client: String,
    slot: Slot,
    assembler: Option<Assembler>,
    need_key: bool,
    last_pli: Option<Instant>,
    /// Repetitions left until something arrives again.
    pli_repeats: u8,
    ssrc: u32,
    /// The publication was authenticated at least once.
    authenticated: bool,
    packets: u64,
}

fn mime_type(codec: Codec) -> &'static str {
    match codec {
        Codec::Opus => MIME_TYPE_OPUS,
        Codec::Vp8 => MIME_TYPE_VP8,
        Codec::H264 => MIME_TYPE_H264,
    }
}

impl Receive {
    /// When to ask again for a keyframe that did not come.
    fn pli_at(&self) -> Option<Instant> {
        let waits = self.slot.is_video() && self.need_key && self.authenticated;
        let at = self.last_pli? + PLI_INTERVAL;
        (waits && self.pli_repeats > 0).then_some(at)
    }
}

pub(crate) struct PeerConfig {
    pub(crate) id: u64,
    pub(crate) ice_servers: Vec<IceServer>,
    pub(crate) relay_only: bool,
}

pub(crate) struct Peer {
    id: u64,
    pc: RTCPeerConnection,
    relay_only: bool,
    servers: Vec<IceServer>,
    hosts: Vec<Host>,
    relays: BTreeMap<u64, Relay>,
    /// Allocations of replaced credentials: they carry the media until it
    /// moved to a new one.
    old_relays: BTreeMap<u64, Relay>,
    next_relay: u64,
    /// Every allocation failed: when to try again, and how often that was.
    relay_retry: Option<Instant>,
    relay_failures: u32,
    net: mpsc::Sender<NetMsg>,
    sends: [Option<Send>; 4],
    receivers: HashMap<String, RTCRtpReceiverId>,
    bindings: HashMap<String, (String, Slot)>,
    receiving: HashMap<String, Receive>,
    drops: BTreeMap<&'static str, u64>,
    ice: RTCIceConnectionState,
    connection: RTCPeerConnectionState,
    state: ConnectionState,
    bwe: Arc<SendSideBwe>,
    feedback: Arc<Mutex<Feedback>>,
    target: i64,
    channel: Option<RTCDataChannelId>,
    meter: Meter,
}

pub(crate) fn enlarge_buffers(socket: &UdpSocket) {
    let socket = socket2::SockRef::from(socket);
    let _ = socket.set_recv_buffer_size(1 << 20);
    let _ = socket.set_send_buffer_size(1 << 20);
}

pub(crate) fn random_u32() -> Result<u32, String> {
    let mut bytes = [0; 4];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    Ok(u32::from_be_bytes(bytes))
}

fn media_engine() -> Result<MediaEngine, String> {
    let mut media = MediaEngine::default();
    let codec =
        |mime: &str, clock_rate, channels, fmtp: &str, payload_type| RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: mime.to_owned(),
                clock_rate,
                channels,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type,
        };
    let err = |e: rtc::shared::error::Error| e.to_string();
    media
        .register_codec(
            codec(MIME_TYPE_OPUS, 48_000, 2, "minptime=10;useinbandfec=1", 111),
            RtpCodecKind::Audio,
        )
        .map_err(err)?;
    for video in [
        codec(MIME_TYPE_VP8, 90_000, 0, "", 96),
        codec(MIME_TYPE_RTX, 90_000, 0, "apt=96", 97),
        codec(MIME_TYPE_H264, 90_000, 0, H264_FMTP, 102),
        codec(MIME_TYPE_RTX, 90_000, 0, "apt=102", 103),
    ] {
        media
            .register_codec(video, RtpCodecKind::Video)
            .map_err(err)?;
    }
    // The server detects speech from this extension only.
    media
        .register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: AUDIO_LEVEL_URI.to_owned(),
            },
            RtpCodecKind::Audio,
            None,
        )
        .map_err(err)?;
    configure_simulcast_extension_headers(&mut media).map_err(err)?;
    Ok(media)
}

/// The address the system routes to the internet from. Datagrams go out of
/// the right interface anyway, and the far side learns that address from the
/// connectivity checks.
fn route_address(v4: bool) -> Option<IpAddr> {
    let (bind, target): (SocketAddr, SocketAddr) = if v4 {
        (
            (Ipv4Addr::UNSPECIFIED, 0).into(),
            (Ipv4Addr::new(192, 0, 2, 1), 80).into(),
        )
    } else {
        (
            (Ipv6Addr::UNSPECIFIED, 0).into(),
            (Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1), 80).into(),
        )
    };
    let probe = std::net::UdpSocket::bind(bind).ok()?;
    probe.connect(target).ok()?;
    let ip = probe.local_addr().ok()?.ip();
    (!ip.is_unspecified()).then_some(ip)
}

impl Peer {
    pub(crate) async fn new(cfg: PeerConfig, net: mpsc::Sender<NetMsg>) -> Result<Self, String> {
        let err = |e: rtc::shared::error::Error| e.to_string();
        let bwe = Arc::new(SendSideBwe::new(SendSideBweConfig {
            initial_bitrate: START_BITRATE,
            min_bitrate: MIN_BITRATE,
            max_bitrate: MAX_BITRATE,
            pacer: Some(Arc::new(NoOpPacer::new())),
            ..SendSideBweConfig::default()
        }));
        let feedback = Arc::new(Mutex::new(Feedback::default()));
        let mut media = media_engine()?;
        let registry = Registry::new().with(
            Layer::from(500),
            Gcc::new(Arc::clone(&bwe), Arc::clone(&feedback)),
        );
        let registry = configure_nack(registry, &mut media);
        let registry = configure_twcc(registry, &mut media).map_err(err)?;
        let registry = configure_rtcp_reports(registry);
        let policy = if cfg.relay_only {
            RTCIceTransportPolicy::Relay
        } else {
            RTCIceTransportPolicy::All
        };
        // The relay-only policy insists on knowing a relay; allocations are ours.
        let ice_servers = turn::turn_urls(&cfg.ice_servers)
            .into_iter()
            .map(|(url, username, credential)| RTCIceServer {
                urls: vec![url.to_string()],
                username,
                credential,
            })
            .collect();
        let pc = RTCPeerConnectionBuilder::new()
            .with_configuration(
                RTCConfigurationBuilder::new()
                    .with_bundle_policy(RTCBundlePolicy::MaxBundle)
                    .with_ice_transport_policy(policy)
                    .with_ice_servers(ice_servers)
                    .build(),
            )
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_multicast_dns_mode(MulticastDnsMode::Disabled)
                    .with_discard_local_candidates_during_ice_restart(true)
                    .build(),
            )
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .build(Instant::now())
            .map_err(err)?;
        let mut peer = Self {
            id: cfg.id,
            pc,
            relay_only: cfg.relay_only,
            servers: cfg.ice_servers,
            hosts: Vec::new(),
            relays: BTreeMap::new(),
            old_relays: BTreeMap::new(),
            next_relay: 0,
            relay_retry: None,
            relay_failures: 0,
            net,
            sends: [None, None, None, None],
            receivers: HashMap::new(),
            bindings: HashMap::new(),
            receiving: HashMap::new(),
            drops: BTreeMap::new(),
            ice: RTCIceConnectionState::New,
            connection: RTCPeerConnectionState::New,
            state: ConnectionState::New,
            bwe,
            feedback,
            target: START_BITRATE,
            channel: None,
            meter: Meter::default(),
        };
        if !peer.relay_only {
            peer.bind_hosts().await?;
        }
        peer.start_relays();
        Ok(peer)
    }

    async fn bind_hosts(&mut self) -> Result<(), String> {
        for v4 in [true, false] {
            // Without a route there is still a server on this computer.
            let ip = match route_address(v4) {
                Some(ip) => ip,
                None if v4 => Ipv4Addr::LOCALHOST.into(),
                None => continue,
            };
            let any: IpAddr = if v4 {
                Ipv4Addr::UNSPECIFIED.into()
            } else {
                Ipv6Addr::UNSPECIFIED.into()
            };
            let socket = match UdpSocket::bind((any, 0)).await {
                Ok(socket) => Arc::new(socket),
                Err(_) if !v4 => continue,
                Err(e) => return Err(format!("opening the voice socket: {e}")),
            };
            enlarge_buffers(&socket);
            let port = socket.local_addr().map_err(|e| e.to_string())?.port();
            let local = SocketAddr::new(ip, port);
            let (peer, net, reading) = (self.id, self.net.clone(), Arc::clone(&socket));
            let index = self.hosts.len();
            let reader = tokio::spawn(async move {
                let mut buf = vec![0; 65_536];
                loop {
                    match reading.recv_from(&mut buf).await {
                        Ok((n, from)) => {
                            let source = Source::Host(index, from, BytesMut::from(&buf[..n]));
                            if net.send(NetMsg { peer, source }).await.is_err() {
                                return;
                            }
                        }
                        // Windows reports ICMP errors of earlier datagrams here.
                        Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                    }
                }
            })
            .abort_handle();
            self.hosts.push(Host {
                v4,
                local,
                socket,
                reader,
            });
        }
        Ok(())
    }

    /// Starts the allocations that are configured and not running.
    fn start_relays(&mut self) {
        for (url, username, password) in turn::turn_urls(&self.servers) {
            let label = format!("{}:{}:{}", url.scheme, url.host, url.port);
            let rank = turn::rank(&url);
            if self
                .relays
                .values()
                .any(|r| (r.url == label && r.rank == rank) || (r.addr.is_some() && r.rank <= rank))
            {
                continue;
            }
            let (peer, relay) = (self.id, self.next_relay);
            self.next_relay += 1;
            let running = turn::spawn(url, username, password, self.net.clone(), move |event| {
                NetMsg {
                    peer,
                    source: Source::Relay(relay, event),
                }
            });
            self.relays.insert(relay, running);
        }
    }

    pub(crate) fn has_relay_server(servers: &[IceServer]) -> bool {
        turn::turn_urls(servers)
            .iter()
            .any(|(_, user, password)| !user.is_empty() && !password.is_empty())
    }

    /// New relay credentials: new allocations, used from the next ICE restart.
    pub(crate) fn replace_relays(&mut self, servers: Vec<IceServer>) {
        self.servers = servers;
        self.relays.retain(|_, r| r.addr.is_some());
        self.old_relays.append(&mut self.relays);
        self.relay_retry = None;
        self.relay_failures = 0;
        self.start_relays();
    }

    /// Whether an allocation with the current credentials exists.
    pub(crate) fn relay_ready(&self) -> bool {
        self.relays.values().any(|r| r.addr.is_some())
    }

    /// Releases the old allocations once the media runs without them.
    fn release_old_relays(&mut self, now: Instant) {
        if self.old_relays.is_empty()
            || !self.relay_ready()
            || self.state != ConnectionState::Connected
        {
            return;
        }
        let Some(selected) = self.selected_relay(now) else {
            return;
        };
        let old = |r: &Relay| r.addr.map(|a| a.to_string()) == selected;
        if selected.is_none() || !self.old_relays.values().any(old) {
            self.old_relays.clear();
        }
    }

    fn candidate(
        &self,
        relay: Option<SocketAddr>,
        addr: SocketAddr,
    ) -> Option<RTCIceCandidateInit> {
        let base_config = CandidateConfig {
            network: "udp".to_owned(),
            address: addr.ip().to_string(),
            port: addr.port(),
            component: 1,
            ..Default::default()
        };
        let candidate = if relay.is_some() {
            // The related address would tell a call partner our own address.
            CandidateRelayConfig {
                base_config,
                rel_addr: "0.0.0.0".to_owned(),
                rel_port: 0,
                ..Default::default()
            }
            .new_candidate_relay()
        } else {
            CandidateHostConfig {
                base_config,
                ..Default::default()
            }
            .new_candidate_host()
        };
        let mut init = RTCIceCandidate::from(&candidate.ok()?).to_json().ok()?;
        init.sdp_mid = self
            .pc
            .local_description()
            .and_then(|d| sections(&d.sdp).into_iter().next())
            .map(|s| s.mid)
            .or_else(|| Some("0".to_owned()));
        init.sdp_mline_index = Some(0);
        Some(init)
    }

    /// Gives the agent every local candidate there is now.
    fn add_local_candidates(&mut self) {
        let hosts = self.hosts.iter().map(|h| self.candidate(None, h.local));
        // A connected peer moves to the new relay only. When there is none, or
        // it did not carry the media, the old one is offered as well.
        let moving = self.relay_ready() && self.state == ConnectionState::Connected;
        let old = self.old_relays.values().filter(|_| !moving);
        let relays = self
            .relays
            .values()
            .chain(old)
            .filter_map(|r| r.addr)
            .map(|addr| self.candidate(Some(addr), addr));
        for init in hosts.chain(relays).flatten().collect::<Vec<_>>() {
            if let Err(e) = self.pc.add_local_candidate(init) {
                tracing::warn!("local ICE candidate rejected: {e}");
            }
        }
    }

    /// Adds a track for `slot`, on a transceiver of the far side when one is
    /// free. Takes effect with the next negotiation.
    pub(crate) fn add_send(&mut self, slot: Slot, codec: Codec) -> Result<(), String> {
        if let Some(send) = &mut self.sends[slot as usize] {
            send.active = true;
            let sender = send.sender;
            return self.prefer_codec(sender, codec);
        }
        let kind = if slot.is_video() {
            RtpCodecKind::Video
        } else {
            RtpCodecKind::Audio
        };
        let ssrc = random_u32()?.max(1);
        let rtx = if slot.is_video() {
            Some(RTCRtpRtxParameters {
                ssrc: random_u32()?.max(1),
            })
        } else {
            None
        };
        let track_id = format!("noxa-{}-{:08x}", slot.as_str(), random_u32()?);
        let track = MediaStreamTrack::new(
            "noxa".to_owned(),
            track_id.clone(),
            track_id.clone(),
            kind,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters {
                    ssrc: Some(ssrc),
                    rtx,
                    ..Default::default()
                },
                ..Default::default()
            }],
        );
        let sender = self.pc.add_track(track).map_err(|e| e.to_string())?;
        self.sends[slot as usize] = Some(Send {
            sender,
            track_id,
            ssrc,
            sequence: random_u32()? as u16,
            active: true,
            h264: H264Payloader::default(),
            vp8: Vp8Payloader::default(),
        });
        self.prefer_codec(sender, codec)
    }

    fn prefer_codec(&mut self, sender: RTCRtpSenderId, codec: Codec) -> Result<(), String> {
        self.name_codec(sender, mime_type(codec))?;
        let order: &[(&str, &str, u8)] = match codec {
            Codec::Opus => return Ok(()),
            Codec::H264 => &[
                (MIME_TYPE_H264, H264_FMTP, 102),
                (MIME_TYPE_RTX, "apt=102", 103),
                (MIME_TYPE_VP8, "", 96),
                (MIME_TYPE_RTX, "apt=96", 97),
            ],
            Codec::Vp8 => &[
                (MIME_TYPE_VP8, "", 96),
                (MIME_TYPE_RTX, "apt=96", 97),
                (MIME_TYPE_H264, H264_FMTP, 102),
                (MIME_TYPE_RTX, "apt=102", 103),
            ],
        };
        // Preferences go into the SDP as given: without these nobody resends a
        // lost packet or asks for a keyframe.
        let feedback = [("nack", ""), ("nack", "pli"), ("transport-cc", "")];
        let feedback = feedback.map(|(typ, parameter)| RTCPFeedback {
            typ: typ.to_owned(),
            parameter: parameter.to_owned(),
        });
        let codecs = order
            .iter()
            .map(|&(mime, fmtp, payload_type)| RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: mime.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: fmtp.to_owned(),
                    rtcp_feedback: if mime == MIME_TYPE_RTX {
                        vec![]
                    } else {
                        feedback.to_vec()
                    },
                },
                payload_type,
            })
            .collect();
        self.pc
            .rtp_transceiver(RTCRtpTransceiverId::from(sender))
            .ok_or("the track has no transceiver")?
            .set_codec_preferences(codecs)
            .map_err(|e| e.to_string())
    }

    /// `rtc` binds only streams with a codec to the interceptors: without that
    /// no lost packet is sent again and nothing measures the path. Naming it
    /// when the track is added would drop all other codecs from the offer.
    fn name_codec(&mut self, sender: RTCRtpSenderId, mime: &str) -> Result<(), String> {
        let mut sender = self
            .pc
            .rtp_sender(sender)
            .ok_or("the track has no sender")?;
        let track = sender.track();
        let mut codings = track.codings().to_vec();
        for coding in &mut codings {
            coding.codec.mime_type = mime.to_owned();
        }
        let track = MediaStreamTrack::new(
            track.stream_id().clone(),
            track.track_id().clone(),
            track.label().clone(),
            track.kind(),
            codings,
        );
        sender.replace_track(track).map_err(|e| e.to_string())
    }

    /// Stops sending; the transceiver stays for the next publication.
    pub(crate) fn stop_send(&mut self, slot: Slot) {
        if let Some(send) = &mut self.sends[slot as usize] {
            send.active = false;
        }
    }

    /// Track ID and slot of every sending section, for the offer. A stopped
    /// one keeps its section, so it keeps its declaration.
    pub(crate) fn track_slots(&self) -> Vec<(String, Slot)> {
        Slot::ALL
            .into_iter()
            .filter_map(|slot| {
                let send = self.sends[slot as usize].as_ref()?;
                Some((send.track_id.clone(), slot))
            })
            .collect()
    }

    pub(crate) fn create_channel(&mut self, label: &str) -> Result<(), String> {
        let channel = self
            .pc
            .create_data_channel(label, None)
            .map_err(|e| e.to_string())?;
        self.channel = Some(channel.id());
        Ok(())
    }

    pub(crate) fn send_text(&mut self, text: String) -> bool {
        self.channel
            .and_then(|id| self.pc.data_channel(id))
            .is_some_and(|mut c| c.send_text(Instant::now(), text).is_ok())
    }

    /// Creates and applies an offer. Local candidates that exist are in it.
    pub(crate) fn offer(&mut self, ice_restart: bool) -> Result<String, String> {
        if ice_restart {
            self.start_relays();
        }
        let offer = self
            .pc
            .create_offer(Some(RTCOfferOptions { ice_restart }))
            .map_err(|e| e.to_string())?;
        self.apply_local(offer, ice_restart)
    }

    fn apply_local(&mut self, sdp: RTCSessionDescription, gather: bool) -> Result<String, String> {
        let first = self.pc.local_description().is_none();
        self.pc
            .set_local_description(Instant::now(), sdp)
            .map_err(|e| e.to_string())?;
        if first || gather {
            for host in &mut self.hosts {
                // The computer may have moved to another network.
                if let Some(ip) = route_address(host.v4) {
                    host.local.set_ip(ip);
                }
            }
            self.add_local_candidates();
        }
        self.local_sdp()
            .ok_or_else(|| "no local description".to_owned())
    }

    pub(crate) fn rollback(&mut self) {
        let rollback = RTCSessionDescription::rollback(None);
        if let Err(e) = rollback.and_then(|sdp| self.pc.set_local_description(Instant::now(), sdp))
        {
            tracing::warn!("rolling back a voice offer failed: {e}");
        }
    }

    /// Forgets an offer of the far side that could not be answered.
    pub(crate) fn rollback_remote(&mut self) {
        let rollback = RTCSessionDescription::rollback(None);
        if let Err(e) = rollback.and_then(|sdp| self.pc.set_remote_description(Instant::now(), sdp))
        {
            tracing::warn!("rolling back a remote voice offer failed: {e}");
        }
    }

    pub(crate) fn accept_answer(&mut self, sdp: &str) -> Result<(), String> {
        let answer = RTCSessionDescription::answer(sdp.to_owned()).map_err(|e| e.to_string())?;
        self.pc
            .set_remote_description(Instant::now(), answer)
            .map_err(|e| e.to_string())
    }

    /// Applies an offer; [`Self::answer`] must follow.
    pub(crate) fn accept_offer(&mut self, sdp: &str) -> Result<(), String> {
        let offer = RTCSessionDescription::offer(sdp.to_owned()).map_err(|e| e.to_string())?;
        self.pc
            .set_remote_description(Instant::now(), offer)
            .map_err(|e| e.to_string())
    }

    /// `restarted`: the offer started a new ICE generation.
    pub(crate) fn answer(&mut self, restarted: bool) -> Result<String, String> {
        let answer = self.pc.create_answer(None).map_err(|e| e.to_string())?;
        self.apply_local(answer, restarted)
    }

    /// With all candidates found so far.
    pub(crate) fn local_sdp(&self) -> Option<String> {
        self.pc.local_description().map(|d| d.sdp)
    }

    pub(crate) fn remote_sdp(&self) -> Option<&str> {
        self.pc.remote_description().map(|d| d.sdp.as_str())
    }

    pub(crate) fn add_remote_candidate(&mut self, init: RTCIceCandidateInit) -> Result<(), String> {
        self.pc
            .add_remote_candidate(init)
            .map_err(|e| e.to_string())
    }

    /// Sets which publication each section carries. A section that changed
    /// starts from nothing, so no frame is shown under the wrong name.
    pub(crate) fn bind(&mut self, bindings: HashMap<String, (String, Slot)>) {
        self.bindings = bindings;
        let mut stale = Vec::new();
        for (track, receive) in &self.receiving {
            let bound = self
                .receivers
                .get(track)
                .and_then(|id| {
                    self.pc
                        .rtp_transceiver(RTCRtpTransceiverId::from(*id))?
                        .mid()
                        .clone()
                })
                .and_then(|mid| self.bindings.get(&mid));
            if bound != Some(&(receive.client.clone(), receive.slot)) {
                stale.push(track.clone());
            }
        }
        for track in stale {
            self.receiving.remove(&track);
        }
    }

    pub(crate) fn state(&self) -> ConnectionState {
        self.state
    }

    /// Whether some section is bound to this publication.
    pub(crate) fn receives(&self, client: &str, slot: Slot) -> bool {
        self.bindings.values().any(|b| b.0 == client && b.1 == slot)
    }

    /// Packets of a publication by SSRC, for the stall check.
    pub(crate) fn packets(&self, client: &str, slot: Slot) -> Option<(u32, u64)> {
        self.receiving
            .values()
            .find(|r| r.client == client && r.slot == slot)
            .map(|r| (r.ssrc, r.packets))
    }

    /// A frame could not be handed out: what follows needs a keyframe.
    pub(crate) fn frame_dropped(&mut self, frame: &ReceivedFrame) {
        for receive in self.receiving.values_mut() {
            if receive.slot.is_video()
                && receive.slot == frame.slot
                && receive.client == frame.client
            {
                receive.need_key = true;
            }
        }
    }

    pub(crate) fn request_keyframe(&mut self, client: &str, slot: Slot, now: Instant) {
        let track = self
            .receiving
            .iter()
            .find(|(_, r)| r.client == client && r.slot == slot)
            .map(|(track, _)| track.clone());
        if let Some(track) = track {
            self.send_pli(&track, now);
        }
    }

    fn send_pli(&mut self, track: &str, now: Instant) {
        let Some(receive) = self.receiving.get_mut(track) else {
            return;
        };
        if receive
            .last_pli
            .is_some_and(|at| now.saturating_duration_since(at) < PLI_INTERVAL)
        {
            return;
        }
        receive.last_pli = Some(now);
        let pli = PictureLossIndication {
            sender_ssrc: 0,
            media_ssrc: receive.ssrc,
        };
        if let Some(mut receiver) = self
            .receivers
            .get(track)
            .and_then(|id| self.pc.rtp_receiver(*id))
        {
            let _ = receiver.write_rtcp(now, vec![Box::new(pli)]);
        }
    }

    /// Encrypts and sends one encoded frame. A frame that cannot be sent
    /// encrypted is dropped, never sent another way.
    pub(crate) fn send_frame(
        &mut self,
        slot: Slot,
        frame: &EncodedFrame,
        crypto: &mut MediaCrypto,
        now: Instant,
    ) -> Result<(), SendDrop> {
        if self.state != ConnectionState::Connected {
            return Err(SendDrop::NotConnected);
        }
        let send = self.sends[slot as usize]
            .as_mut()
            .filter(|s| s.active)
            .ok_or(SendDrop::NotPublished)?;
        let mime = mime_type(frame.codec);
        let mut sender = self
            .pc
            .rtp_sender(send.sender)
            .ok_or(SendDrop::NotPublished)?;
        let parameters = &sender.get_parameters().rtp_parameters;
        let payload_type = parameters
            .codecs
            .iter()
            .find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(mime))
            .map(|c| c.payload_type)
            .ok_or(SendDrop::Codec)?;
        let apt = format!("apt={payload_type}");
        let is_rtx = |c: &&RTCRtpCodecParameters| c.rtp_codec.sdp_fmtp_line == apt;
        if let Some(rtx) = parameters.codecs.iter().find(is_rtx) {
            let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
            feedback.rtx_types.insert(payload_type, rtx.payload_type);
        }
        let level_id = parameters
            .header_extensions
            .iter()
            .find(|e| e.uri == AUDIO_LEVEL_URI)
            .and_then(|e| u8::try_from(e.id).ok());
        let encrypted = crypto
            .encrypt(
                slot,
                frame.codec,
                &frame.data,
                send.ssrc,
                frame.rtp_timestamp,
            )
            .map_err(|_| SendDrop::NoKey)?;
        let payloads: Vec<Bytes> = match frame.codec {
            Codec::Opus => vec![encrypted.into()],
            Codec::H264 => send
                .h264
                .payload(MTU, &encrypted)
                .into_iter()
                .map(Bytes::from)
                .collect(),
            Codec::Vp8 => send
                .vp8
                .payload(MTU.into(), &encrypted.into())
                .map_err(|_| SendDrop::Codec)?,
        };
        let count = payloads.len();
        for (i, payload) in payloads.into_iter().enumerate() {
            let mut header = rtc::rtp::header::Header {
                version: 2,
                marker: slot.is_video() && i + 1 == count,
                payload_type,
                sequence_number: send.sequence,
                timestamp: frame.rtp_timestamp,
                ssrc: send.ssrc,
                ..Default::default()
            };
            if let (Some(id), Some(level)) = (level_id, frame.audio_level) {
                let byte = level.level.min(127) | u8::from(level.voice) << 7;
                let _ = header.set_extension(id, Bytes::copy_from_slice(&[byte]));
            }
            send.sequence = send.sequence.wrapping_add(1);
            sender
                .write_rtp(now, rtc::rtp::Packet { header, payload })
                .map_err(|e| {
                    tracing::debug!("sending media failed: {e}");
                    SendDrop::NotConnected
                })?;
        }
        Ok(())
    }

    pub(crate) fn receive(&mut self, msg: NetMsg, now: Instant, out: &mut Vec<PeerEvent>) {
        let (local, from, data) = match msg.source {
            Source::Host(index, from, data) => match self.hosts.get(index) {
                Some(host) => (host.local, from, data),
                None => return,
            },
            Source::Relay(id, event) => match event {
                RelayEvent::Data(from, data) => {
                    let relay = self.relays.get(&id).or_else(|| self.old_relays.get(&id));
                    let Some(addr) = relay.and_then(|r| r.addr) else {
                        return;
                    };
                    (addr, from, data)
                }
                RelayEvent::Ready(addr) => {
                    let Some(relay) = self.relays.get_mut(&id) else {
                        return;
                    };
                    relay.addr = Some(addr);
                    self.relay_failures = 0;
                    let rank = relay.rank;
                    self.relays
                        .retain(|_, r| r.addr.is_some() || r.rank <= rank);
                    if self.pc.local_description().is_some()
                        && let Some(init) = self.candidate(Some(addr), addr)
                        && self.pc.add_local_candidate(init.clone()).is_ok()
                    {
                        out.push(PeerEvent::Candidate(init));
                    }
                    return;
                }
                RelayEvent::Failed(reason) => {
                    self.old_relays.remove(&id);
                    if let Some(relay) = self.relays.remove(&id) {
                        tracing::warn!("relay {}: {reason}", relay.url);
                        if self.relays.is_empty() {
                            let wait = Duration::from_secs(1 << self.relay_failures.min(5));
                            self.relay_failures += 1;
                            self.relay_retry = Some(now + wait.min(RELAY_RETRY_MAX));
                        }
                    }
                    return;
                }
            },
        };
        let _ = self.pc.handle_read(TaggedBytesMut {
            now,
            transport: TransportContext {
                local_addr: local,
                peer_addr: from,
                ecn: None,
                transport_protocol: TransportProtocol::UDP,
            },
            message: data,
        });
    }

    pub(crate) fn poll_timeout(&mut self, now: Instant) -> Instant {
        let frames = self
            .receiving
            .values()
            .filter_map(|r| r.assembler.as_ref()?.deadline());
        let requests = self.receiving.values().filter_map(Receive::pli_at);
        frames
            .chain(requests)
            .chain(self.pc.poll_timeout())
            .chain(self.relay_retry)
            .min()
            .unwrap_or(now + Duration::from_secs(1))
    }

    /// Runs timers, takes everything received and sends everything queued.
    pub(crate) fn poll(
        &mut self,
        now: Instant,
        crypto: &mut MediaCrypto,
        out: &mut Vec<PeerEvent>,
    ) {
        if self.relay_retry.take_if(|at| *at <= now).is_some() {
            self.start_relays();
        }
        if self.pc.poll_timeout().is_some_and(|at| at <= now) {
            let _ = self.pc.handle_timeout(now);
        }
        while let Some(event) = self.pc.poll_event() {
            self.event(event, out);
        }
        while let Some(message) = self.pc.poll_read() {
            match message.message {
                RTCMessage::RtpPacket(track, packet) => self.rtp(&track, packet, crypto, now, out),
                RTCMessage::DataChannelMessage(id, message) => {
                    if self.channel == Some(id)
                        && message.is_string
                        && let Ok(text) = String::from_utf8(message.data.to_vec())
                    {
                        out.push(PeerEvent::ChannelText(text));
                    }
                }
                _ => {}
            }
        }
        let due: Vec<String> = self
            .receiving
            .iter()
            .filter(|(_, r)| {
                r.assembler
                    .as_ref()
                    .and_then(Assembler::deadline)
                    .is_some_and(|at| at <= now)
            })
            .map(|(track, _)| track.clone())
            .collect();
        for track in due {
            let frames = self
                .receiving
                .get_mut(&track)
                .and_then(|r| r.assembler.as_mut())
                .map(|a| a.take_frames(now))
                .unwrap_or_default();
            self.video_frames(&track, frames, crypto, now, out);
        }
        let silent: Vec<String> = self
            .receiving
            .iter_mut()
            .filter(|(_, r)| r.pli_at().is_some_and(|at| at <= now))
            .map(|(track, r)| {
                r.pli_repeats -= 1;
                track.clone()
            })
            .collect();
        for track in silent {
            self.send_pli(&track, now);
        }
        self.take_feedback(now, out);
        self.flush();
    }

    fn event(&mut self, event: RTCPeerConnectionEvent, out: &mut Vec<PeerEvent>) {
        match event {
            RTCPeerConnectionEvent::OnIceConnectionStateChangeEvent(state) => self.ice = state,
            RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => self.connection = state,
            RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                self.receivers.insert(init.track_id, init.receiver_id);
                return;
            }
            RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnClose(track)) => {
                self.receivers.remove(&track);
                self.receiving.remove(&track);
                return;
            }
            RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) => {
                self.channel = Some(id);
                out.push(PeerEvent::ChannelOpen);
                return;
            }
            _ => return,
        }
        // DTLS can fail on a working path, and the path under working DTLS.
        let state = match (self.connection, self.ice) {
            (RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed, _)
            | (_, RTCIceConnectionState::Failed | RTCIceConnectionState::Closed) => {
                ConnectionState::Failed
            }
            (RTCPeerConnectionState::Disconnected, _)
            | (_, RTCIceConnectionState::Disconnected) => ConnectionState::Disconnected,
            (RTCPeerConnectionState::Connected, _) => ConnectionState::Connected,
            (_, RTCIceConnectionState::New) => ConnectionState::New,
            _ => ConnectionState::Connecting,
        };
        if state != self.state {
            self.state = state;
            out.push(PeerEvent::State(state));
        }
    }

    /// Counts a frame that was not sent; before the first connection that is
    /// normal.
    pub(crate) fn count_unsent(&mut self, reason: SendDrop) {
        let name = match reason {
            SendDrop::NotConnected | SendDrop::NotPublished => return,
            SendDrop::NoKey => "send-no-key",
            SendDrop::Codec => "send-codec",
        };
        self.drop_frame(name);
    }

    fn drop_frame(&mut self, reason: &'static str) {
        *self.drops.entry(reason).or_default() += 1;
    }

    fn rtp(
        &mut self,
        track: &str,
        packet: rtc::rtp::Packet,
        crypto: &mut MediaCrypto,
        now: Instant,
        out: &mut Vec<PeerEvent>,
    ) {
        let header = &packet.header;
        if packet.payload.is_empty() {
            return; // padding of a bandwidth probe
        }
        let Some(id) = self.receivers.get(track).copied() else {
            return self.drop_frame(DropReason::Unbound.as_str());
        };
        if !self.receiving.contains_key(track) {
            let mid = self
                .pc
                .rtp_transceiver(RTCRtpTransceiverId::from(id))
                .and_then(|t| t.mid().clone());
            let Some((client, slot)) = mid.and_then(|mid| self.bindings.get(&mid)).cloned() else {
                return self.drop_frame(DropReason::Unbound.as_str());
            };
            self.receiving.insert(
                track.to_owned(),
                Receive {
                    client,
                    slot,
                    assembler: None,
                    need_key: true,
                    last_pli: None,
                    pli_repeats: PLI_REPEATS,
                    ssrc: header.ssrc,
                    authenticated: false,
                    packets: 0,
                },
            );
        }
        let codec = self.pc.rtp_receiver(id).and_then(|mut receiver| {
            let codecs = &receiver.get_parameters().rtp_parameters.codecs;
            let mime = &codecs
                .iter()
                .find(|c| c.payload_type == header.payload_type)?
                .rtp_codec
                .mime_type;
            [
                (MIME_TYPE_OPUS, Codec::Opus),
                (MIME_TYPE_VP8, Codec::Vp8),
                (MIME_TYPE_H264, Codec::H264),
            ]
            .into_iter()
            .find(|(name, _)| mime.eq_ignore_ascii_case(name))
            .map(|(_, codec)| codec)
        });
        let Some(receive) = self.receiving.get_mut(track) else {
            return;
        };
        receive.ssrc = header.ssrc;
        receive.packets += 1;
        receive.pli_repeats = PLI_REPEATS;
        let Some(codec) = codec.filter(|c| (*c == Codec::Opus) != receive.slot.is_video()) else {
            return self.drop_frame(DropReason::Codec.as_str());
        };
        if codec == Codec::Opus {
            // One RTP packet is one encrypted frame.
            match crypto.decrypt(&receive.client, receive.slot, codec, &packet.payload, now) {
                Ok(data) => {
                    receive.authenticated = true;
                    out.push(PeerEvent::Frame(ReceivedFrame {
                        client: receive.client.clone(),
                        slot: receive.slot,
                        codec,
                        sequence: header.sequence_number,
                        rtp_timestamp: header.timestamp,
                        data,
                        keyframe: true,
                        received: now,
                    }));
                }
                Err(reason) => self.drop_frame(reason.as_str()),
            }
            return;
        }
        if receive
            .assembler
            .as_ref()
            .is_none_or(|a| a.codec() != codec)
        {
            receive.assembler = Some(Assembler::new(codec));
            receive.need_key = true;
        }
        let frames = receive
            .assembler
            .as_mut()
            .map(|a| {
                a.push(
                    header.sequence_number,
                    header.timestamp,
                    header.marker,
                    packet.payload.clone(),
                    now,
                )
            })
            .unwrap_or_default();
        self.video_frames(track, frames, crypto, now, out);
    }

    fn video_frames(
        &mut self,
        track: &str,
        frames: Vec<crate::video::Frame>,
        crypto: &mut MediaCrypto,
        now: Instant,
        out: &mut Vec<PeerEvent>,
    ) {
        for frame in frames {
            let Some(receive) = self.receiving.get_mut(track) else {
                return;
            };
            let Some(codec) = receive.assembler.as_ref().map(Assembler::codec) else {
                return;
            };
            receive.need_key |= frame.after_loss;
            match crypto.decrypt(&receive.client, receive.slot, codec, &frame.data, now) {
                Ok(data) => {
                    receive.authenticated = true;
                    let keyframe = is_keyframe(codec, &data);
                    receive.need_key &= !keyframe;
                    if !receive.need_key {
                        out.push(PeerEvent::Frame(ReceivedFrame {
                            client: receive.client.clone(),
                            slot: receive.slot,
                            codec,
                            sequence: frame.sequence,
                            rtp_timestamp: frame.timestamp,
                            data,
                            keyframe,
                            received: now,
                        }));
                    }
                }
                Err(reason) => {
                    receive.need_key = true;
                    self.drop_frame(reason.as_str());
                }
            }
        }
        if self
            .receiving
            .get(track)
            .is_some_and(|r| r.need_key && r.authenticated)
        {
            self.send_pli(track, now);
        }
    }

    fn take_feedback(&mut self, now: Instant, out: &mut Vec<PeerEvent>) {
        let (keyframes, remb) = {
            let mut feedback = self.feedback.lock().unwrap_or_else(PoisonError::into_inner);
            (std::mem::take(&mut feedback.keyframes), feedback.remb)
        };
        for slot in Slot::ALL {
            if let Some(send) = self.sends[slot as usize].as_ref()
                && send.active
                && slot.is_video()
                && keyframes.contains(&send.ssrc)
            {
                out.push(PeerEvent::KeyframeNeeded(slot));
            }
        }
        let mut target = self.bwe.get_target_bitrate();
        if let Some((limit, at)) = remb
            && now.saturating_duration_since(at) < REMB_EXPIRY
        {
            target = target.min(limit).max(MIN_BITRATE);
        }
        // Encoders need not follow every small step.
        if (target - self.target).abs() * 20 > self.target {
            self.target = target;
            out.push(PeerEvent::TargetBitrate);
        }
    }

    pub(crate) fn target_bitrate(&self) -> i64 {
        self.target
    }

    #[cfg(test)]
    pub(crate) fn set_target_bitrate(&mut self, target: i64) {
        self.target = target;
    }

    pub(crate) fn flush(&mut self) {
        while let Some(message) = self.pc.poll_write() {
            let (local, to) = (message.transport.local_addr, message.transport.peer_addr);
            if let Some(relay) = self
                .relays
                .values()
                .chain(self.old_relays.values())
                .find(|r| r.addr == Some(local))
            {
                relay.send(to, message.message);
            } else if let Some(host) = self.hosts.iter().find(|h| h.local == local) {
                // A full socket drops the datagram like the network would.
                let _ = host.socket.try_send_to(&message.message, to);
            }
        }
    }

    /// The local relay address that carries the media. `None` without a
    /// path, `Some(None)` on a direct one.
    pub(crate) fn selected_relay(&mut self, now: Instant) -> Option<Option<String>> {
        let report = self.pc.get_stats(now, rtc::statistics::StatsSelector::None);
        let id = &report.transport()?.selected_candidate_pair_id;
        let Some(RTCStatsReportEntry::IceCandidatePair(pair)) = report.get(id) else {
            return None;
        };
        let Some(RTCStatsReportEntry::LocalCandidate(c)) = report.get(&pair.local_candidate_id)
        else {
            return None;
        };
        let relayed = c.candidate_type == RTCIceCandidateType::Relay;
        Some(relayed.then(|| endpoint(c.address.as_deref().unwrap_or(""), c.port)))
    }

    /// Called every second.
    pub(crate) fn stats(&mut self, now: Instant) -> TransportStats {
        self.release_old_relays(now);
        let report = self.pc.get_stats(now, rtc::statistics::StatsSelector::None);
        let mic = self.sends[Slot::Mic as usize].as_ref().map(|s| s.ssrc);
        let mut stats = self.meter.read(&report, mic, now);
        stats.available_outgoing_bitrate = self.target.max(0) as u64;
        for (kind, receive) in self.receiving.values().map(|r| (r.ssrc, r)) {
            if let Some(track) = stats.tracks.iter_mut().find(|t| t.ssrc == kind) {
                track.client.clone_from(&receive.client);
                track.slot = Some(receive.slot);
                // The library reports RTP timestamp units.
                track.jitter_ms /= if receive.slot.is_video() { 90.0 } else { 48.0 };
                stats.jitter_ms = stats.jitter_ms.max(track.jitter_ms);
            }
        }
        stats.tracks.retain(|t| t.slot.is_some());
        stats.dropped_frames = self
            .drops
            .iter()
            .map(|(reason, count)| ((*reason).to_owned(), *count))
            .collect();
        stats
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        // Says goodbye to the far side before the sockets go.
        let _ = self.pc.close();
        self.flush();
        for host in &self.hosts {
            host.reader.abort();
        }
        let _ = self.bwe.close();
    }
}

/// Written like a [`SocketAddr`], which puts IPv6 addresses in brackets.
fn endpoint(address: &str, port: u16) -> String {
    match address.parse::<IpAddr>() {
        Ok(ip) => SocketAddr::new(ip, port).to_string(),
        Err(_) => format!("{address}:{port}"),
    }
}

/// One media section of a description.
pub(crate) struct Section {
    pub(crate) mid: String,
    pub(crate) kind: String,
    pub(crate) track: String,
    /// The far side sends on it.
    pub(crate) sends: bool,
}

pub(crate) fn sections(sdp: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    for line in sdp.lines() {
        if let Some(media) = line.strip_prefix("m=") {
            let mut fields = media.split_ascii_whitespace();
            let kind = fields.next().unwrap_or_default().to_owned();
            out.push(Section {
                mid: String::new(),
                sends: fields.next() != Some("0") && (kind == "audio" || kind == "video"),
                kind,
                track: String::new(),
            });
            continue;
        }
        let Some(section) = out.last_mut() else {
            continue;
        };
        if let Some(mid) = line.strip_prefix("a=mid:") {
            section.mid = mid.trim().to_owned();
        } else if let Some(msid) = line.strip_prefix("a=msid:") {
            section.track = msid
                .split_ascii_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_owned();
        } else if line == "a=inactive" || line == "a=recvonly" {
            section.sends = false;
        }
    }
    out
}

/// The publication each section of a channel description carries. Track IDs
/// are "<client>" for the microphone and "<client>|<slot>" otherwise.
pub(crate) fn channel_bindings(sdp: &str) -> HashMap<String, (String, Slot)> {
    sections(sdp)
        .into_iter()
        .filter(|s| s.sends && !s.track.is_empty())
        .filter_map(|s| {
            let (client, slot) = s.track.split_once('|').unwrap_or((&s.track, ""));
            let slot = Slot::parse(slot)?;
            (slot.is_video() == (s.kind == "video") && !client.is_empty())
                .then(|| (s.mid, (client.to_owned(), slot)))
        })
        .collect()
}

/// Names one peer connection of the far side; it stays through every offer
/// and answer of that connection (RFC 8829 section 5.2.1).
pub(crate) fn far_session(sdp: &str) -> Option<&str> {
    let origin = sdp.lines().find_map(|l| l.strip_prefix("o="))?;
    origin.split_ascii_whitespace().nth(1)
}

/// The ICE credentials of a description: a different set is another transport.
pub(crate) fn ice_identity(sdp: &str) -> Vec<&str> {
    let mut lines: Vec<&str> = sdp
        .lines()
        .filter(|l| l.starts_with("a=ice-ufrag:") || l.starts_with("a=ice-pwd:"))
        .collect();
    lines.sort_unstable();
    lines.dedup();
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bindings_name_active_sections_only() {
        let sdp = "v=0\r\na=ice-ufrag:u\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=msid:s bob\r\na=sendrecv\r\n\
            m=video 9 UDP/TLS/RTP/SAVPF 96\r\na=mid:1\r\na=msid:s bob|screen\r\na=sendonly\r\n\
            m=audio 0 UDP/TLS/RTP/SAVPF 111\r\na=mid:2\r\na=msid:s carol\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:3\r\na=msid:s dave\r\na=inactive\r\n\
            m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:4\r\na=msid:s eve|cam\r\n\
            m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\na=mid:5\r\n";
        let bound = channel_bindings(sdp);
        assert_eq!(bound.len(), 2);
        assert_eq!(bound["0"], ("bob".to_owned(), Slot::Mic));
        assert_eq!(bound["1"], ("bob".to_owned(), Slot::Screen));
    }

    async fn peer() -> Peer {
        let (net, _) = mpsc::channel(1);
        let config = PeerConfig {
            id: 1,
            ice_servers: Vec::new(),
            relay_only: false,
        };
        Peer::new(config, net).await.unwrap()
    }

    #[tokio::test]
    async fn video_offers_ask_for_repairs() {
        for codec in [Codec::Vp8, Codec::H264] {
            let mut peer = peer().await;
            peer.add_send(Slot::Cam, codec).unwrap();
            let sdp = peer.offer(false).unwrap();
            for payload_type in [96, 102] {
                for feedback in ["nack", "nack pli", "transport-cc"] {
                    let line = format!("a=rtcp-fb:{payload_type} {feedback}");
                    assert!(sdp.lines().any(|l| l == line), "{line} is missing\n{sdp}");
                }
            }
        }
    }

    #[test]
    fn endpoints_are_written_like_socket_addresses() {
        for text in ["192.0.2.1:3478", "[2001:db8::1]:3478"] {
            let addr: SocketAddr = text.parse().unwrap();
            assert_eq!(endpoint(&addr.ip().to_string(), addr.port()), text);
        }
        assert_eq!(endpoint("2001:DB8:0::1", 1), "[2001:db8::1]:1");
    }

    #[tokio::test]
    async fn a_keyframe_request_is_repeated_while_nothing_arrives() {
        let mut peer = peer().await;
        let start = Instant::now();
        let mut crypto = MediaCrypto::new();
        let frozen = Receive {
            client: "a".to_owned(),
            slot: Slot::Cam,
            assembler: Some(Assembler::new(Codec::Vp8)),
            need_key: true,
            last_pli: Some(start),
            pli_repeats: PLI_REPEATS,
            ssrc: 1,
            authenticated: true,
            packets: 1,
        };
        peer.receiving.insert("t".to_owned(), frozen);
        let asked = |peer: &Peer| peer.receiving["t"].last_pli.unwrap();
        for n in 1..=u32::from(PLI_REPEATS) {
            let due = start + PLI_INTERVAL * n;
            assert!(peer.poll_timeout(start) <= due);
            let early = due - Duration::from_millis(1);
            peer.poll(early, &mut crypto, &mut Vec::new());
            assert!(asked(&peer) < due);
            peer.poll(due, &mut crypto, &mut Vec::new());
            assert_eq!(asked(&peer), due);
        }
        // Not forever, and not once the picture is back.
        let last = asked(&peer);
        peer.poll(last + PLI_INTERVAL * 4, &mut crypto, &mut Vec::new());
        assert_eq!(asked(&peer), last);
        let receive = peer.receiving.get_mut("t").unwrap();
        receive.pli_repeats = PLI_REPEATS;
        assert!(receive.pli_at().is_some());
        receive.need_key = false;
        assert!(receive.pli_at().is_none());
    }
}
