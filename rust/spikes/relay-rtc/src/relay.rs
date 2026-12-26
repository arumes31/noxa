//! The media relay: one `RTCPeerConnection` per client on one shared UDP
//! socket, slot-based routing, server-created offers, fault injection.

use bytes::BytesMut;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Attribute, Interceptor, Packet, Registry, Slot, StreamInfo, TaggedPacket};
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::certificate::{CertificateParams, RTCCertificate};
use rtc::peer_connection::configuration::interceptor_registry::{configure_nack, configure_rtcp_reports, configure_twcc_receiver_only};
use rtc::peer_connection::configuration::media_engine::{MediaEngine, MIME_TYPE_H264, MIME_TYPE_OPUS, MIME_TYPE_VP8};
use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
use rtc::peer_connection::configuration::RTCConfigurationBuilder;
use rtc::peer_connection::event::{RTCPeerConnectionEvent, RTCTrackEvent};
use rtc::peer_connection::message::{RTCMessage, TaggedRTCMessage};
use rtc::peer_connection::sdp::RTCSessionDescription;
use rtc::peer_connection::transport::{CandidateConfig, CandidateHostConfig, RTCIceCandidate, RTCIceCandidateInit};
use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RTCRtpHeaderExtensionCapability,
    RtpCodecKind,
};
use rtc::rtp_transceiver::{RTCRtpReceiverId, RTCRtpSenderId, RTCRtpTransceiverId};
use rtc::sansio::Protocol;
use rtc::shared::error::Error;
use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};

/// A member of this channel gets only its own media back.
pub const ECHO: i64 = 2;
/// The channel the recorder tap listens to.
const TAP: i64 = 1;
// The Go test harness timers (media-bridge.md section 10.6).
const DEBOUNCE: Duration = Duration::from_millis(20);
const RATE_LIMIT: Duration = Duration::from_millis(150);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESENDS: u32 = 5;
const PLI_MIN_GAP: Duration = Duration::from_secs(1);

/// Marks inbound RTCP for delivery to the application, so that a viewer's
/// PLI/FIR reaches `poll_read` (rtc consumes RTCP in its interceptors otherwise).
#[derive(Default)]
struct DeliverRtcp {
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for DeliverRtcp {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = Error;
    type Time = Instant;

    fn handle_read(&mut self, mut msg: TaggedPacket) -> Result<(), Error> {
        if matches!(msg.message.packet, Packet::Rtcp(_)) {
            msg.message.add(Attribute::DeliverToApplication);
        }
        self.read.push_back(msg);
        Ok(())
    }
    fn poll_read(&mut self) -> Option<TaggedPacket> {
        self.read.pop_front()
    }
    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Error> {
        self.write.push_back(msg);
        Ok(())
    }
    fn poll_write(&mut self) -> Option<TaggedPacket> {
        self.write.pop_front()
    }
    fn handle_timeout(&mut self, _now: Instant) -> Result<(), Error> {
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

/// One track the relay sends to a subscriber: (publisher, slot).
struct Out {
    sender: RTCRtpSenderId,
    ssrc: u32,
    // Continuity across source changes and gated gaps: the subscriber sees one
    // SSRC with sequence numbers and timestamps that never jump back.
    src_ssrc: u32,
    seq_off: u16,
    ts_off: u32,
    last_seq: u16,
    last_ts: u32,
    open: bool,
    pt: HashMap<String, Option<u8>>, // mime -> payload type on this leg
}

struct TrackIn {
    receiver: RTCRtpReceiverId,
    video: bool,
    ssrc: u32,
    last: Instant,
}

struct PendingOffer {
    sdp: String,
    resend_at: Instant,
    delay: Duration,
    resends: u32,
}

struct Peer {
    pc: RTCPeerConnection,
    ufrag: String,
    answered: bool,
    offer: Option<PendingOffer>,
    dirty: Option<Instant>,
    last_offer: Instant,
    decl: HashMap<String, String>, // client track id -> slot
    tracks: HashMap<String, TrackIn>,
    pt_in: HashMap<u8, Option<String>>, // inbound payload type -> mime
    outs: HashMap<(String, String), Out>,
    own: HashMap<RTCRtpTransceiverId, bool>, // transceivers the relay created -> is video
    kinds: HashMap<String, bool>,            // mid -> is video, from the client's offers
    client_sendonly: HashSet<String>,        // mids the client only sends on
}

impl Peer {
    fn slot_of(&self, track_id: &str, video: bool) -> String {
        if let Some(slot) = self.decl.get(track_id) {
            if ["mic", "cam", "screen", "screenaudio"].contains(&slot.as_str()) {
                return slot.clone();
            }
        }
        (if video { "cam" } else { "mic" }).to_owned()
    }

    /// Reads kind and direction of every section of a client offer.
    fn note_client_sections(&mut self, sdp: &str) {
        self.client_sendonly.clear();
        for section in sdp.split("\r\nm=").skip(1) {
            let Some(mid) = section.lines().find_map(|l| l.strip_prefix("a=mid:")) else { continue };
            self.kinds.insert(mid.to_owned(), section.starts_with("video"));
            if section.lines().any(|l| l == "a=sendonly") {
                self.client_sendonly.insert(mid.to_owned());
            }
        }
    }

    /// `add_track` takes the first free transceiver of the kind. True when that
    /// one is a section the client only sends on: a track put there would be
    /// announced but could never flow.
    fn add_track_would_hit_client_sendonly(&mut self, video: bool) -> bool {
        for tid in self.pc.get_transceivers().collect::<Vec<_>>() {
            let Some(t) = self.pc.rtp_transceiver(tid) else { continue };
            if t.stopped() || t.sender().is_some() {
                continue;
            }
            let mid = t.mid().clone();
            let kind = self.own.get(&tid).copied().or_else(|| mid.as_ref().and_then(|m| self.kinds.get(m).copied()));
            if kind == Some(video) {
                return mid.is_some_and(|m| self.client_sendonly.contains(&m));
            }
        }
        false
    }

    fn unnegotiated_output(&mut self) -> bool {
        let senders: Vec<RTCRtpSenderId> = self.outs.values().map(|o| o.sender).collect();
        senders.into_iter().any(|s| self.pc.rtp_transceiver(s.into()).is_some_and(|t| t.mid().is_none()))
    }

    fn renegotiated(&mut self) {
        self.pt_in.clear();
        for out in self.outs.values_mut() {
            out.pt.clear();
        }
    }
}

struct Reorder {
    counts: HashMap<(SocketAddr, [u8; 4]), u64>,
    held: HashMap<(SocketAddr, [u8; 4]), Vec<u8>>,
}

#[derive(Default)]
struct Pli {
    last: Option<Instant>,
    due: Vec<Instant>,
}

pub struct Relay {
    sock: UdpSocket,
    local: SocketAddr,
    cert: RTCCertificate,
    /// The one host candidate of the relay, as a candidate line.
    pub candidate: String,
    peers: HashMap<String, Peer>,
    members: HashMap<String, i64>, // routing membership: client -> channel
    addrs: HashMap<SocketAddr, String>,
    pubs: HashMap<(String, String), u64>, // (publisher, slot) -> generation
    next_generation: u64,
    watches: HashSet<(String, String, String)>, // (viewer, publisher, slot)
    pli: HashMap<(String, String), Pli>,
    next_ssrc: u32,
    /// Events for clients (server offers), drained by the bridge.
    pub events: Vec<(String, Value)>,
    /// audio, audio encrypted, video frames, video frames encrypted
    pub tap: [u64; 4],
    /// `Some(counter)` while every 10th SRTP datagram is dropped.
    pub loss: Option<u64>,
    reorder: Option<Reorder>,
    pub reordered: u64,
}

/// Milliseconds since the first log line, for reading the relay log.
pub fn stamp() -> u128 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis()
}

fn is_srtp(datagram: &[u8]) -> bool {
    datagram.first().is_some_and(|b| (128..=191).contains(b))
}

/// The browser's frame encryption appends `IV (12) | 12 | key index`.
fn encrypted_tail(payload: &[u8]) -> bool {
    let n = payload.len();
    n >= 31 && payload[n - 2] == 12 && payload[n - 1] < 16
}

/// The local ufrag in the USERNAME of a STUN binding request ("local:remote").
fn stun_local_ufrag(d: &[u8]) -> Option<&str> {
    if d.len() < 20 || d[0] != 0 || d[1] != 1 || d[4..8] != [0x21, 0x12, 0xA4, 0x42] {
        return None;
    }
    let mut at = 20;
    while at + 4 <= d.len() {
        let (kind, len) = (u16::from_be_bytes([d[at], d[at + 1]]), u16::from_be_bytes([d[at + 2], d[at + 3]]) as usize);
        let value = d.get(at + 4..at + 4 + len)?;
        if kind == 0x0006 {
            return std::str::from_utf8(value).ok()?.split(':').next();
        }
        at += 4 + len.div_ceil(4) * 4;
    }
    None
}

impl Relay {
    pub fn new(sock: UdpSocket) -> Relay {
        let local = sock.local_addr().unwrap();
        let provider = rtc::crypto::default_provider().expect("crypto provider");
        // One certificate for the whole process, like the Go relay.
        let cert = RTCCertificate::generate(
            provider.crypto(),
            rtc::crypto::SignatureScheme::EcdsaP256Sha256,
            CertificateParams::new(vec!["noxa-relay".to_owned()]).expect("certificate params"),
        )
        .expect("certificate");
        let host = CandidateHostConfig {
            base_config: CandidateConfig {
                network: "udp".to_owned(),
                address: local.ip().to_string(),
                port: local.port(),
                component: 1,
                ..Default::default()
            },
            ..Default::default()
        }
        .new_candidate_host()
        .expect("host candidate");
        let candidate = RTCIceCandidate::from(&host).to_json().expect("candidate line").candidate;
        Relay {
            sock,
            local,
            cert,
            candidate,
            peers: HashMap::new(),
            members: HashMap::new(),
            addrs: HashMap::new(),
            pubs: HashMap::new(),
            next_generation: 0,
            watches: HashSet::new(),
            pli: HashMap::new(),
            next_ssrc: 0x4e58_0000,
            events: vec![],
            tap: [0; 4],
            loss: None,
            reorder: None,
            reordered: 0,
        }
    }

    fn new_pc(&self) -> Result<RTCPeerConnection, Error> {
        let codec = |mime: &str, clock_rate, channels, fmtp: &str, payload_type| RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: mime.to_owned(),
                clock_rate,
                channels,
                sdp_fmtp_line: fmtp.to_owned(),
                rtcp_feedback: vec![],
            },
            payload_type,
            ..Default::default()
        };
        // Only codecs whose encrypted frames keep the bytes a relay needs
        // (media-bridge.md 5.4). No RTX in this spike.
        let mut media = MediaEngine::default();
        media.register_codec(codec(MIME_TYPE_OPUS, 48000, 2, "minptime=10;useinbandfec=1", 111), RtpCodecKind::Audio)?;
        media.register_codec(codec(MIME_TYPE_VP8, 90000, 0, "", 96), RtpCodecKind::Video)?;
        media.register_codec(
            codec(MIME_TYPE_H264, 90000, 0, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f", 102),
            RtpCodecKind::Video,
        )?;
        let registry = Registry::new().with(Slot::from(14_000), DeliverRtcp::default());
        // `register_default_interceptors` without the two RID extensions. rtc
        // 0.21 cannot be told an extension id; it gave them 1 and 2, which
        // are Chromium's ids for audio level and abs-send-time, and a client
        // offer then failed now and then ("BUNDLE ... collision for header
        // extension id=2"). MID and transport-cc take the ids of the client's
        // first offer. shortcut: no simulcast; it needs fixed ids (Go: 246, 245).
        let registry = configure_nack(registry, &mut media);
        media.register_header_extension(
            RTCRtpHeaderExtensionCapability { uri: "urn:ietf:params:rtp-hdrext:sdes:mid".to_owned() },
            RtpCodecKind::Video,
            None,
        )?;
        let registry = configure_rtcp_reports(configure_twcc_receiver_only(registry, &mut media)?);
        RTCPeerConnectionBuilder::new()
            .with_configuration(RTCConfigurationBuilder::new().with_certificates(vec![self.cert.clone()]).build())
            // Browser mDNS candidates are discarded; the browser's own checks
            // reach the relay as peer-reflexive candidates.
            .with_setting_engine(SettingEngineBuilder::new().with_multicast_dns_mode(MulticastDnsMode::Disabled).build())
            .with_media_engine(media)
            .with_interceptor_registry(registry)
            .build(Instant::now())
    }

    pub fn has_peer(&self, id: &str) -> bool {
        self.peers.contains_key(id)
    }

    pub fn join(&mut self, id: &str, channel: i64) {
        // A repeated join of the same channel keeps publications and watches.
        if self.members.insert(id.to_owned(), channel) == Some(channel) {
            return;
        }
        self.forget_video(id);
        self.sync_all();
    }

    pub fn leave(&mut self, id: &str) {
        self.members.remove(id);
        self.forget_video(id);
        self.sync_all();
    }

    fn forget_video(&mut self, id: &str) {
        self.pubs.retain(|(p, _), _| p != id);
        self.watches.retain(|(v, p, _)| v != id && p != id);
    }

    /// Closes the media peer. Routing membership goes with it unless the relay
    /// itself gave up on a client that never answers.
    pub fn close_peer(&mut self, id: &str, keep_membership: bool) {
        if let Some(mut peer) = self.peers.remove(id) {
            let _ = peer.pc.close();
            while let Some(msg) = peer.pc.poll_write() {
                self.egress(&msg.message, msg.transport.peer_addr);
            }
        }
        self.addrs.retain(|_, peer| peer != id);
        if !keep_membership {
            self.members.remove(id);
        }
        self.forget_video(id);
        self.sync_all();
    }

    /// Makes every subscriber's output tracks match the channel membership.
    fn sync_all(&mut self) {
        let mut ids: Vec<String> = self.peers.keys().cloned().collect();
        ids.sort();
        for id in ids {
            self.sync(&id);
        }
    }

    fn sync(&mut self, subscriber: &str) {
        let mut publishers: Vec<String> = match self.members.get(subscriber) {
            None => vec![],
            Some(&ECHO) => vec![subscriber.to_owned()],
            Some(&channel) => self.members.iter().filter(|(m, c)| **c == channel && *m != subscriber).map(|(m, _)| m.clone()).collect(),
        };
        publishers.sort();
        let mut want = vec![];
        for p in &publishers {
            want.push((p.clone(), "mic"));
            want.push((p.clone(), "cam"));
            for extra in ["screen", "screenaudio"] {
                if self.peers.get(p).is_some_and(|peer| peer.decl.values().any(|slot| slot == extra)) {
                    want.push((p.clone(), extra));
                }
            }
        }
        let peer = self.peers.get_mut(subscriber).unwrap();
        let mut changed = false;
        let gone: Vec<(String, String)> = peer.outs.keys().filter(|(p, _)| !publishers.contains(p)).cloned().collect();
        for key in gone {
            let out = peer.outs.remove(&key).unwrap();
            let _ = peer.pc.remove_track(out.sender);
            changed = true;
        }
        for (publisher, slot) in want {
            let key = (publisher.clone(), slot.to_owned());
            if peer.outs.contains_key(&key) {
                continue;
            }
            let video = slot == "cam" || slot == "screen";
            // MSID as the clients expect it (media-bridge.md 5.2).
            let (stream_id, track_id) = match slot {
                "mic" => (format!("noxa-{publisher}"), publisher.clone()),
                _ => (format!("noxa-{publisher}|{slot}"), format!("{publisher}|{slot}")),
            };
            self.next_ssrc += 1;
            let ssrc = self.next_ssrc;
            let track = MediaStreamTrack::new(
                stream_id,
                track_id.clone(),
                track_id,
                if video { RtpCodecKind::Video } else { RtpCodecKind::Audio },
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(ssrc), ..Default::default() },
                    ..Default::default()
                }],
            );
            let added = if peer.add_track_would_hit_client_sendonly(video) {
                peer.pc.add_transceiver_from_track(track, None).map(RTCRtpSenderId::from)
            } else {
                peer.pc.add_track(track)
            };
            match added {
                Ok(sender) => {
                    peer.own.insert(sender.into(), video);
                    peer.outs.insert(
                        key,
                        Out { sender, ssrc, src_ssrc: 0, seq_off: 0, ts_off: 0, last_seq: 0, last_ts: 0, open: false, pt: HashMap::new() },
                    );
                    changed = true;
                }
                Err(e) => eprintln!("relay: add track {publisher}|{slot} for {subscriber}: {e}"),
            }
        }
        if changed && peer.dirty.is_none() {
            peer.dirty = Some(Instant::now());
        }
    }

    /// A client offer: answer it. The first one creates the peer.
    pub fn client_offer(&mut self, id: &str, sdp: &str, slots: HashMap<String, String>) -> Result<String, String> {
        let now = Instant::now();
        let first = !self.peers.contains_key(id);
        if first {
            let pc = self.new_pc().map_err(|e| e.to_string())?;
            self.peers.insert(
                id.to_owned(),
                Peer {
                    pc,
                    ufrag: String::new(),
                    answered: false,
                    offer: None,
                    dirty: None,
                    last_offer: now - RATE_LIMIT,
                    decl: HashMap::new(),
                    tracks: HashMap::new(),
                    pt_in: HashMap::new(),
                    outs: HashMap::new(),
                    own: HashMap::new(),
                    kinds: HashMap::new(),
                    client_sendonly: HashSet::new(),
                },
            );
        }
        let peer = self.peers.get_mut(id).unwrap();
        if peer.offer.is_some() {
            // The clients retry on exactly this text.
            return Err("webrtc negotiation collision".to_owned());
        }
        peer.decl = slots;
        peer.note_client_sections(sdp);
        // Output tracks exist before the offer is applied, so that one can ride
        // on the client's own sendrecv section; others see new slots now.
        self.sync_all();
        let candidate = self.candidate.clone();
        let peer = self.peers.get_mut(id).unwrap();
        let answer = (|| -> Result<String, Error> {
            peer.pc.set_remote_description(now, RTCSessionDescription::offer(sdp.to_owned())?)?;
            if first {
                peer.pc.add_local_candidate(RTCIceCandidateInit { candidate, ..Default::default() })?;
            }
            let answer = peer.pc.create_answer(None)?;
            peer.pc.set_local_description(now, answer)?;
            Ok(peer.pc.local_description().map(|d| d.sdp).unwrap_or_default())
        })();
        let answer = match answer {
            Ok(answer) => answer,
            Err(e) => {
                if first {
                    self.close_peer(id, true);
                }
                return Err(e.to_string());
            }
        };
        if let Some(ufrag) = answer.lines().find_map(|l| l.strip_prefix("a=ice-ufrag:")) {
            peer.ufrag = ufrag.to_owned();
        }
        peer.answered = true;
        peer.renegotiated();
        // An answer has only the client's sections; the rest needs an offer.
        peer.dirty = peer.unnegotiated_output().then_some(now);
        Ok(answer)
    }

    /// The client's answer to the outstanding server offer.
    pub fn client_answer(&mut self, id: &str, sdp: &str) -> Result<(), String> {
        let peer = self.peers.get_mut(id).ok_or("webrtc: no peer connection for client")?;
        if peer.offer.is_none() {
            return Err("webrtc: no offer is waiting for an answer".to_owned());
        }
        let description = RTCSessionDescription::answer(sdp.to_owned()).map_err(|e| e.to_string())?;
        // On failure the offer stays outstanding and is sent again.
        peer.pc.set_remote_description(Instant::now(), description).map_err(|e| format!("setting remote answer: {e}"))?;
        peer.offer = None;
        peer.renegotiated();
        Ok(())
    }

    pub fn remote_candidate(&mut self, id: &str, candidate: &str, mid: &str, index: u16) {
        let Some(peer) = self.peers.get_mut(id) else { return };
        let init = RTCIceCandidateInit {
            candidate: candidate.to_owned(),
            sdp_mid: Some(mid.to_owned()),
            sdp_mline_index: Some(index),
            ..Default::default()
        };
        // Like Go: a candidate that cannot be used is only logged.
        if let Err(e) = peer.pc.add_remote_candidate(init) {
            eprintln!("relay: candidate from {id} ignored: {e}");
        }
    }

    pub fn publish(&mut self, id: &str, slot: &str, active: bool, generation: u64) -> Option<u64> {
        if slot != "cam" && slot != "screen" {
            return None;
        }
        let key = (id.to_owned(), slot.to_owned());
        if active {
            if !self.members.contains_key(id) || self.pubs.contains_key(&key) {
                return None;
            }
            self.next_generation += 1;
            self.pubs.insert(key, self.next_generation);
            Some(self.next_generation)
        } else {
            if self.pubs.get(&key) != Some(&generation) {
                return None;
            }
            self.pubs.remove(&key);
            self.watches.retain(|(_, p, s)| !(p == id && s == slot));
            Some(generation)
        }
    }

    pub fn watch(&mut self, viewer: &str, publisher: &str, slot: &str) -> Option<u64> {
        let generation = *self.pubs.get(&(publisher.to_owned(), slot.to_owned()))?;
        let channel = *self.members.get(viewer)?;
        if channel == ECHO || self.members.get(publisher) != Some(&channel) {
            return None;
        }
        self.watches.insert((viewer.to_owned(), publisher.to_owned(), slot.to_owned()));
        // A watch has to start with a keyframe. shortcut: no keyframe detection,
        // so ask now and twice more; upgrade to "retry until a keyframe passed".
        let now = Instant::now();
        let pli = self.pli.entry((publisher.to_owned(), slot.to_owned())).or_default();
        pli.due = vec![now, now + Duration::from_secs(1), now + Duration::from_secs(3)];
        Some(generation)
    }

    /// `/keyframe`: a viewer asks through signaling (media-bridge.md 4.12).
    pub fn viewer_keyframe(&mut self, id: &str, publisher: &str, slot: &str) -> bool {
        let key = (publisher.to_owned(), slot.to_owned());
        if id == publisher {
            let arriving = self.peers.get(id).is_some_and(|peer| {
                peer.tracks.iter().any(|(track, t)| t.video && peer.slot_of(track, true) == slot && t.last.elapsed() < Duration::from_secs(2))
            });
            if !(self.members.contains_key(id) && self.pubs.contains_key(&key) && arriving) {
                return false;
            }
            self.send_pli(publisher, slot);
            return true;
        }
        if !self.peers.get(id).is_some_and(|peer| peer.outs.contains_key(&key)) {
            return false;
        }
        if self.watches.contains(&(id.to_owned(), publisher.to_owned(), slot.to_owned())) {
            self.send_pli(publisher, slot);
        }
        true
    }

    /// Asks the publisher for a keyframe, at most once a second per source.
    fn send_pli(&mut self, publisher: &str, slot: &str) -> bool {
        let now = Instant::now();
        let pli = self.pli.entry((publisher.to_owned(), slot.to_owned())).or_default();
        if pli.last.is_some_and(|last| now - last < PLI_MIN_GAP) {
            return false;
        }
        let Some(peer) = self.peers.get_mut(publisher) else { return false };
        let source = peer.tracks.iter().filter(|(track, t)| t.video && peer.slot_of(track, true) == slot).max_by_key(|(_, t)| t.last);
        let Some((receiver, media_ssrc)) = source.map(|(_, t)| (t.receiver, t.ssrc)) else { return false };
        let Some(mut receiver) = peer.pc.rtp_receiver(receiver) else { return false };
        if receiver.write_rtcp(now, vec![Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc })]).is_err() {
            return false;
        }
        pli.last = Some(now);
        true
    }

    /// One datagram from the shared socket: find its peer, feed it.
    pub fn datagram(&mut self, data: &[u8], from: SocketAddr) {
        // A connectivity check names the peer by its ufrag; the browser's
        // address is not known before (mDNS candidates).
        if let Some(ufrag) = stun_local_ufrag(data) {
            if let Some((id, _)) = self.peers.iter().find(|(_, p)| p.ufrag == ufrag) {
                self.addrs.insert(from, id.clone());
            }
        }
        let Some(peer) = self.addrs.get(&from).and_then(|id| self.peers.get_mut(id)) else { return };
        let _ = peer.pc.handle_read(TaggedBytesMut {
            now: Instant::now(),
            transport: TransportContext { local_addr: self.local, peer_addr: from, ecn: None, transport_protocol: TransportProtocol::UDP },
            message: BytesMut::from(data),
        });
    }

    /// Timers, media forwarding, server offers. Called after every datagram
    /// and at least every 5 ms.
    pub fn tick(&mut self, now: Instant) {
        let ids: Vec<String> = self.peers.keys().cloned().collect();
        for id in &ids {
            let Some(peer) = self.peers.get_mut(id) else { continue };
            if peer.pc.poll_timeout().is_some_and(|at| at <= now) {
                let _ = peer.pc.handle_timeout(now);
            }
            self.pump(id);
        }
        let due: Vec<(String, String)> = self.pli.iter().filter(|(_, p)| p.due.first().is_some_and(|at| *at <= now)).map(|(k, _)| k.clone()).collect();
        for (publisher, slot) in due {
            // Stays due until the publisher's video has arrived and the PLI went out.
            if self.send_pli(&publisher, &slot) || !self.pubs.contains_key(&(publisher.clone(), slot.clone())) {
                self.pli.get_mut(&(publisher, slot)).unwrap().due.remove(0);
            }
        }
        for id in &ids {
            self.offer_tick(id, now);
        }
        self.flush();
    }

    fn offer_tick(&mut self, id: &str, now: Instant) {
        let Some(peer) = self.peers.get_mut(id) else { return };
        if let Some(offer) = &mut peer.offer {
            if now < offer.resend_at {
                return;
            }
            if offer.resends == MAX_RESENDS {
                eprintln!("relay: {id} never answered, closing its peer");
                self.close_peer(id, true);
                return;
            }
            offer.resends += 1;
            offer.delay = (offer.delay * 2).min(Duration::from_secs(30));
            offer.resend_at = now + offer.delay;
            self.events.push((id.to_owned(), json!({"type": "offer", "sdp": offer.sdp})));
            return;
        }
        let ready = peer.answered && peer.dirty.is_some_and(|since| now - since >= DEBOUNCE) && now - peer.last_offer >= RATE_LIMIT;
        if !ready {
            return;
        }
        peer.dirty = None;
        let offer = peer.pc.create_offer(None).and_then(|offer| {
            peer.pc.set_local_description(now, offer)?;
            Ok(peer.pc.local_description().map(|d| d.sdp).unwrap_or_default())
        });
        match offer {
            Ok(sdp) => {
                eprintln!("relay: {} offer to {id}", stamp());
                peer.last_offer = now;
                peer.offer = Some(PendingOffer { sdp: sdp.clone(), resend_at: now + ANSWER_TIMEOUT, delay: ANSWER_TIMEOUT, resends: 0 });
                self.events.push((id.to_owned(), json!({"type": "offer", "sdp": sdp})));
            }
            Err(e) => eprintln!("relay: offer for {id}: {e}"),
        }
    }

    /// Takes what one peer connection produced: tracks, media, feedback.
    fn pump(&mut self, id: &str) {
        let Some(peer) = self.peers.get_mut(id) else { return };
        while let Some(event) = peer.pc.poll_event() {
            match event {
                RTCPeerConnectionEvent::OnTrack(RTCTrackEvent::OnOpen(init)) => {
                    let video = peer.pc.rtp_receiver(init.receiver_id).is_some_and(|r| r.track().kind() == RtpCodecKind::Video);
                    peer.tracks.insert(init.track_id, TrackIn { receiver: init.receiver_id, video, ssrc: init.ssrc, last: Instant::now() });
                }
                RTCPeerConnectionEvent::OnConnectionStateChangeEvent(state) => eprintln!("relay: {id} connection {state}"),
                _ => {}
            }
        }
        let (mut media, mut keyframes) = (vec![], vec![]);
        while let Some(TaggedRTCMessage { message, .. }) = peer.pc.poll_read() {
            match message {
                RTCMessage::RtpPacket(track_id, packet) => media.push((track_id, packet)),
                RTCMessage::RtcpPacket(_, packets) => {
                    for packet in packets {
                        if let Some(pli) = packet.as_any().downcast_ref::<PictureLossIndication>() {
                            keyframes.push(pli.media_ssrc);
                        } else if let Some(fir) = packet.as_any().downcast_ref::<FullIntraRequest>() {
                            keyframes.extend(fir.fir.iter().map(|entry| entry.ssrc));
                        }
                    }
                }
                _ => {}
            }
        }
        for (track_id, packet) in media {
            self.route(id, &track_id, packet);
        }
        for ssrc in keyframes {
            // PLI/FIR from a viewer on one of its outputs: pass it on to the
            // publisher, but only while that viewer watches the slot.
            let Some(peer) = self.peers.get(id) else { break };
            let Some((publisher, slot)) = peer.outs.iter().find(|(_, out)| out.ssrc == ssrc).map(|(key, _)| key.clone()) else { continue };
            if self.watches.contains(&(id.to_owned(), publisher.clone(), slot.clone())) {
                self.send_pli(&publisher, &slot);
            }
        }
    }

    /// Forwards one RTP packet of `from` to everyone who should get it.
    fn route(&mut self, from: &str, track_id: &str, packet: rtc::rtp::Packet) {
        let now = Instant::now();
        let Some(&channel) = self.members.get(from) else { return };
        let Some(peer) = self.peers.get_mut(from) else { return };
        let Some(track) = peer.tracks.get_mut(track_id) else { return };
        track.ssrc = packet.header.ssrc;
        track.last = now;
        let (video, receiver) = (track.video, track.receiver);
        let slot = peer.slot_of(track_id, video);
        let payload_type = packet.header.payload_type;
        if !peer.pt_in.contains_key(&payload_type) {
            let mime = peer.pc.rtp_receiver(receiver).and_then(|mut r| {
                r.get_parameters().rtp_parameters.codecs.iter().find(|c| c.payload_type == payload_type).map(|c| c.rtp_codec.mime_type.to_lowercase())
            });
            peer.pt_in.insert(payload_type, mime);
        }
        let Some(mime) = peer.pt_in[&payload_type].clone() else { return };

        // The recorder tap of channel 1: mic audio of every member and one
        // video slot per member (screen once declared, else camera).
        if channel == TAP && !packet.payload.is_empty() {
            let tap_video = if peer.decl.values().any(|s| s == "screen") { "screen" } else { "cam" };
            if slot == "mic" {
                self.tap[0] += 1;
                self.tap[1] += encrypted_tail(&packet.payload) as u64;
            } else if slot == tap_video && packet.header.marker {
                self.tap[2] += 1;
                self.tap[3] += encrypted_tail(&packet.payload) as u64;
            }
        }

        let subscribers: Vec<String> = if channel == ECHO {
            vec![from.to_owned()]
        } else {
            self.members.iter().filter(|(m, c)| **c == channel && *m != from).map(|(m, _)| m.clone()).collect()
        };
        for subscriber in subscribers {
            let watching = |slot: &str| self.watches.contains(&(subscriber.clone(), from.to_owned(), slot.to_owned()));
            let allowed = match slot.as_str() {
                "mic" => true,
                "screenaudio" => watching("screen"),
                video_slot => self.pubs.contains_key(&(from.to_owned(), video_slot.to_owned())) && watching(video_slot),
            };
            let Some(peer) = self.peers.get_mut(&subscriber) else { continue };
            let Some(out) = peer.outs.get_mut(&(from.to_owned(), slot.clone())) else { continue };
            if !allowed {
                out.open = false;
                continue;
            }
            let Some(mut sender) = peer.pc.rtp_sender(out.sender) else { continue };
            let leg_pt = *out.pt.entry(mime.clone()).or_insert_with(|| {
                sender.get_parameters().rtp_parameters.codecs.iter().find(|c| c.rtp_codec.mime_type.eq_ignore_ascii_case(&mime)).map(|c| c.payload_type)
            });
            let Some(leg_pt) = leg_pt else { continue };
            let header = &packet.header;
            if !out.open || out.src_ssrc != header.ssrc {
                // A new source, or the gate opened again: go on right after
                // the last packet this subscriber got.
                out.seq_off = out.last_seq.wrapping_add(1).wrapping_sub(header.sequence_number);
                out.ts_off = out.last_ts.wrapping_add(if video { 3000 } else { 960 }).wrapping_sub(header.timestamp);
                out.src_ssrc = header.ssrc;
                out.open = true;
            }
            let (seq, ts) = (header.sequence_number.wrapping_add(out.seq_off), header.timestamp.wrapping_add(out.ts_off));
            if seq.wrapping_sub(out.last_seq) < 0x8000 {
                (out.last_seq, out.last_ts) = (seq, ts);
            }
            // Payload untouched; publisher header extensions are not passed on.
            let forwarded = rtc::rtp::Packet {
                header: rtc::rtp::header::Header {
                    version: 2,
                    padding: header.padding,
                    marker: header.marker,
                    payload_type: leg_pt,
                    sequence_number: seq,
                    timestamp: ts,
                    ssrc: out.ssrc,
                    ..Default::default()
                },
                payload: packet.payload.clone(),
            };
            let _ = sender.write_rtp(now, forwarded);
        }
    }

    /// Sends everything the peer connections want on the wire.
    pub fn flush(&mut self) {
        let mut out = vec![];
        for peer in self.peers.values_mut() {
            while let Some(msg) = peer.pc.poll_write() {
                out.push((msg.message, msg.transport.peer_addr));
            }
        }
        for (data, to) in out {
            self.egress(&data, to);
        }
    }

    /// The only place that writes to the socket; the faults of
    /// media-bridge.md section 6 act here, below SRTP.
    fn egress(&mut self, data: &[u8], to: SocketAddr) {
        if !is_srtp(data) {
            let _ = self.sock.send_to(data, to);
            return;
        }
        if let Some(count) = &mut self.loss {
            *count += 1;
            if *count % 10 == 0 {
                return;
            }
        }
        let Some(reorder) = &mut self.reorder else {
            let _ = self.sock.send_to(data, to);
            return;
        };
        // Per stream (destination and SSRC): hold every 7th datagram and send
        // it right after the next one.
        let key = (to, data.get(8..12).map(|s| [s[0], s[1], s[2], s[3]]).unwrap_or_default());
        let count = reorder.counts.entry(key).or_default();
        *count += 1;
        let held = reorder.held.remove(&key);
        if held.is_none() && *count % 7 == 0 {
            reorder.held.insert(key, data.to_vec());
            self.reordered += 1;
            return;
        }
        let _ = self.sock.send_to(data, to);
        if let Some(held) = held {
            let _ = self.sock.send_to(&held, to);
        }
    }

    pub fn set_reorder(&mut self, active: bool) {
        if let Some(reorder) = self.reorder.take() {
            for ((to, _), data) in reorder.held {
                let _ = self.sock.send_to(&data, to);
            }
        }
        if active {
            self.reorder = Some(Reorder { counts: HashMap::new(), held: HashMap::new() });
        }
    }
}
