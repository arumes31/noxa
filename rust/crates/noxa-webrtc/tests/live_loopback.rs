//! Live end-to-end WebRTC loopback integration tests using real `rtc` 0.21.5
//! (`crypto-aws-lc-rs`, zero `ring`) PeerConnections over real loopback UDP
//! sockets, driving `Engine`, `Router`, and `Voice` with real SDP offers,
//! answers, ICE candidates, DTLS handshakes, SRTP media, VAD, video watch
//! consent, echo/whisper isolation, and recorder taps.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_traffic::Counter;
use noxa_webrtc::{
    AUDIO_LEVEL_URI, CancelFlag, ChannelAudio, ConnectionState, Engine, InboundRtcp, LocalTrack,
    MAX_REMOTE_ICE_CANDIDATES, MEDIA_OPUS_PAYLOAD_TYPE, MIME_TYPE_H264, MIME_TYPE_H265,
    MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaCommit, MediaDelivery, MediaEgressStream, MediaPolicy,
    MediaTicket, MediaWriteError, NetworkConfig, PeerConnectionWrapper, PeerError,
    ReceiverRecoveryError, RemoteIcePolicy, RemoteTrack, Router, RtpCodecCapability,
    RtpCodecParameters, RtpHeader, RtpPacket, SECOND, SLOT_CAM, SLOT_MIC, SLOT_SCREEN,
    SLOT_SCREEN_AUDIO, ScopedTrackWriter, SenderReport, SignalingState, StreamRouteRequest,
    StreamTimingRequest, TIMING_TRANSPORT_URI, TrackReader, TrackWriter, VideoBounds,
    VideoTrackReader, Voice, extract_sdp_ufrag, now_time, ntp_duration, offer_restarts_ice,
    server_ntp,
};

struct RecordingTap {
    packets: Mutex<Vec<RtpPacket>>,
}

impl RecordingTap {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            packets: Mutex::new(Vec::new()),
        })
    }

    fn count(&self) -> usize {
        self.packets.lock().unwrap().len()
    }
}

impl TrackWriter for RecordingTap {
    fn write_rtp(&self, pkt: &RtpPacket) -> Result<(), MediaWriteError> {
        self.packets.lock().unwrap().push(pkt.clone());
        Ok(())
    }
}

struct LoopbackClient {
    id: String,
    engine: Arc<Engine>,
    pc: Arc<PeerConnectionWrapper>,
    audio_tx: Arc<LocalTrack>,
    video_tx: Arc<LocalTrack>,
    received_audio: Arc<Mutex<Vec<RtpPacket>>>,
    received_video: Arc<Mutex<Vec<RtpPacket>>>,
    connected: Arc<AtomicBool>,
}

impl LoopbackClient {
    fn new(id: &str) -> Self {
        let engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: "127.0.0.1:0".to_owned(),
                ..NetworkConfig::default()
            },
        )
        .expect("client engine");
        let pc = engine.new_peer_connection(id).expect("client pc");
        let received_audio = Arc::new(Mutex::new(Vec::new()));
        let received_video = Arc::new(Mutex::new(Vec::new()));
        let connected = Arc::new(AtomicBool::new(false));

        let ra = Arc::clone(&received_audio);
        let rv = Arc::clone(&received_video);
        pc.set_on_track(Arc::new(move |track: Arc<RemoteTrack>| {
            let dst = if track.is_video() {
                Arc::clone(&rv)
            } else {
                Arc::clone(&ra)
            };
            std::thread::spawn(move || {
                while let Some(pkt) = track.read_rtp() {
                    dst.lock().unwrap().push(pkt);
                }
            });
        }));

        let audio_tx = pc
            .add_track(
                &format!("client-{id}-mic"),
                &format!("track-{id}-mic"),
                false,
                RtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    ..RtpCodecCapability::default()
                },
                false,
            )
            .expect("add client audio track");

        let video_tx = pc
            .add_track(
                &format!("client-{id}-cam"),
                &format!("track-{id}-cam"),
                true,
                RtpCodecCapability {
                    mime_type: MIME_TYPE_VP8.to_owned(),
                    clock_rate: 90_000,
                    ..RtpCodecCapability::default()
                },
                false,
            )
            .expect("add client video track");

        Self {
            id: id.to_owned(),
            engine,
            pc,
            audio_tx,
            video_tx,
            received_audio,
            received_video,
            connected,
        }
    }

    fn connect_to(&self, voice: &Arc<Voice>) {
        let mut slots = HashMap::new();
        slots.insert(self.audio_tx.track_id().to_owned(), SLOT_MIC.to_owned());
        slots.insert(self.video_tx.track_id().to_owned(), SLOT_CAM.to_owned());
        voice.declare_track_slots(&self.id, &slots);

        let offer = self.pc.create_offer().expect("client create_offer");
        let pc_for_srv_cand = Arc::clone(&self.pc);
        let answer = voice
            .handle_offer(
                &self.id,
                &offer,
                Some(Arc::new(move |cand: &str, mid: &str, idx: u16| {
                    let _ = pc_for_srv_cand.add_ice_candidate(cand, Some(mid), Some(idx));
                })),
            )
            .expect("voice handle_offer");

        self.pc
            .handle_answer(&answer)
            .expect("client handle_answer");

        for cand in self.pc.local_candidates() {
            voice
                .add_ice_candidate(
                    &self.id,
                    &cand.candidate,
                    &cand.sdp_mid,
                    cand.sdp_mline_index,
                )
                .expect("voice add_ice_candidate");
        }
    }

    fn wait_connected(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.pc.connection_state() == ConnectionState::Connected {
                self.connected.store(true, Ordering::Release);
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    fn audio_count(&self) -> usize {
        self.received_audio.lock().unwrap().len()
    }

    fn video_count(&self) -> usize {
        self.received_video.lock().unwrap().len()
    }

    fn close(&self) {
        self.pc.close();
        self.engine.close();
    }
}

fn make_opus_packet(
    seq: u16,
    ts: u32,
    payload: &[u8],
    audio_level_ext: Option<(u8, u8)>,
) -> RtpPacket {
    let mut header = RtpHeader {
        version: 2,
        marker: false,
        payload_type: MEDIA_OPUS_PAYLOAD_TYPE,
        sequence_number: seq,
        timestamp: ts,
        ssrc: 0x1122_3344,
        ..RtpHeader::default()
    };
    if let Some((ext_id, level)) = audio_level_ext {
        let _ = header.set_extension(ext_id, vec![0x80 | (level & 0x7f)]);
    }
    RtpPacket {
        header,
        payload: payload.to_vec(),
        padding_size: 0,
    }
}

fn make_vp8_keyframe(seq: u16, ts: u32, w: u16, h: u16, pic_id: u16) -> RtpPacket {
    let payload = vec![
        0x90,
        0xe0,
        0x80 | ((pic_id >> 8) as u8),
        pic_id as u8,
        1,
        1,
        0x10,
        0x00,
        0x00,
        0x9d,
        0x01,
        0x2a,
        (w & 0xff) as u8,
        (w >> 8) as u8,
        (h & 0xff) as u8,
        (h >> 8) as u8,
    ];
    RtpPacket {
        header: RtpHeader {
            version: 2,
            marker: true,
            payload_type: 96,
            sequence_number: seq,
            timestamp: ts,
            ssrc: 0x5566_7788,
            ..RtpHeader::default()
        },
        payload,
        padding_size: 0,
    }
}

fn make_vp8_delta(seq: u16, ts: u32, pic_id: u16) -> RtpPacket {
    let payload = vec![
        0x90,
        0xe0,
        0x80 | ((pic_id >> 8) as u8),
        pic_id as u8,
        1,
        1,
        0x11,
        0x00,
        0x00,
        0x01,
    ];
    RtpPacket {
        header: RtpHeader {
            version: 2,
            marker: true,
            payload_type: 96,
            sequence_number: seq,
            timestamp: ts,
            ssrc: 0x5566_7788,
            ..RtpHeader::default()
        },
        payload,
        padding_size: 0,
    }
}

fn find_ext_id(sdp: &str, uri: &str) -> Option<u8> {
    for line in sdp.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("a=extmap:") {
            let mut parts = rest.split_whitespace();
            let id_part = parts.next()?;
            let ext_uri = parts.next()?;
            if ext_uri == uri {
                let raw_id = id_part.split('/').next()?;
                return raw_id.parse().ok();
            }
        }
    }
    None
}

fn wire_renegotiation(
    voice: &Arc<Voice>,
    clients: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>>,
) {
    let v_weak = Arc::downgrade(voice);
    voice.set_offer_sender(Some(Arc::new(move |client_id: &str, offer_sdp: &str| {
        let Some(pc) = clients.lock().unwrap().get(client_id).cloned() else {
            return Err("unknown test client".to_owned());
        };
        let answer = pc.handle_offer(offer_sdp).map_err(|e| e.to_string())?;
        if let Some(v) = v_weak.upgrade() {
            v.handle_answer(client_id, &answer)
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    })));
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    pred()
}

#[test]
fn live_loopback_two_peer_audio_video_fanout_and_recorder_tap() {
    let traffic = Arc::new(Counter::new());
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            traffic: Some(Arc::clone(&traffic)),
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    assert!(
        !engine.dtls_fingerprint().is_empty(),
        "aws-lc-rs DTLS certificate must produce a non-empty SHA-256 fingerprint"
    );

    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(50),
        Duration::from_secs(2),
    );

    let speaking_events = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
    let spk_clone = Arc::clone(&speaking_events);
    voice.set_handlers(
        None,
        Some(Arc::new(move |cid: &str, speaking: bool| {
            spk_clone.lock().unwrap().push((cid.to_owned(), speaking));
        })),
    );

    let audio_tap = RecordingTap::new();
    let video_tap = RecordingTap::new();
    voice.add_tap(
        1,
        "rec-ch1",
        Some(Arc::clone(&audio_tap) as Arc<dyn TrackWriter>),
        Some(Arc::clone(&video_tap) as Arc<dyn TrackWriter>),
    );

    let clients_map: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));

    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    clients_map
        .lock()
        .unwrap()
        .insert("alice".to_owned(), Arc::clone(&alice.pc));
    clients_map
        .lock()
        .unwrap()
        .insert("bob".to_owned(), Arc::clone(&bob.pc));

    voice.join_channel("alice", 1);
    voice.join_channel("bob", 1);

    alice.connect_to(&voice);
    bob.connect_to(&voice);

    assert!(
        alice.wait_connected(Duration::from_secs(10)),
        "alice failed to connect over loopback ICE/DTLS"
    );
    assert!(
        bob.wait_connected(Duration::from_secs(10)),
        "bob failed to connect over loopback ICE/DTLS"
    );
    assert_eq!(voice.peer_count(), 2);

    // Wait briefly for alice's renegotiation offer/answer (which carries bob's tracks) to settle.
    assert!(wait_until(Duration::from_secs(5), || {
        alice.pc.local_description().is_some()
            && bob.pc.local_description().is_some()
            && engine
                .peer_connection("alice")
                .is_some_and(|p| p.connection_state() == ConnectionState::Connected)
            && engine
                .peer_connection("bob")
                .is_some_and(|p| p.connection_state() == ConnectionState::Connected)
    }));

    // 1. Live audio fanout (Alice -> SFU -> Bob + Recorder Audio Tap + VAD)
    let alice_ext_id = alice
        .pc
        .remote_description()
        .and_then(|s| find_ext_id(&s, AUDIO_LEVEL_URI))
        .expect("expected RFC 6464 audio-level header extension to be negotiated in SDP");

    for i in 0u16..20 {
        let pkt = make_opus_packet(
            100 + i,
            4800 + u32::from(i) * 960,
            &[0xf8, 0xff, 0xfe, i as u8],
            Some((alice_ext_id, 20)),
        );
        let _ = alice.audio_tx.write_rtp_packet(&pkt);
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        wait_until(Duration::from_secs(5), || {
            bob.audio_count() >= 5 && audio_tap.count() >= 5
        }),
        "expected bob (got {}) and audio tap (got {}) to receive Alice's live SRTP audio",
        bob.audio_count(),
        audio_tap.count()
    );

    assert!(
        wait_until(Duration::from_secs(2), || {
            speaking_events
                .lock()
                .unwrap()
                .iter()
                .any(|(id, spk)| id == "alice" && *spk)
        }),
        "expected VAD speaking event for alice"
    );

    // Verify traffic counter recorded real UDP bytes on both directions.
    let counts = traffic.snapshot();
    assert!(counts.in_bytes > 0 && counts.out_bytes > 0);

    // 2. Live video publish + watch consent + fanout + recorder video tap + revoke
    let pub_gen = voice
        .publish_video("alice", SLOT_CAM, 0, true)
        .expect("publish alice cam");
    let bob_session = voice.video_watch_session("bob");
    let started = voice
        .watch_video("bob", "alice", SLOT_CAM, pub_gen, 1, bob_session, true)
        .expect("bob watches alice cam");
    assert!(started);

    let pubs = voice.video_publications("bob");
    assert_eq!(pubs.len(), 1);
    assert_eq!(pubs[0].publisher_id, "alice");
    assert_eq!(pubs[0].slot, SLOT_CAM);

    // Send a VP8 keyframe followed by delta frames.
    for i in 0u16..15 {
        let pkt = if i == 0 || i == 5 {
            make_vp8_keyframe(200 + i, 9000 + u32::from(i) * 3000, 640, 360, 10 + i)
        } else {
            make_vp8_delta(200 + i, 9000 + u32::from(i) * 3000, 10 + i)
        };
        let _ = alice.video_tx.write_rtp_packet(&pkt);
        std::thread::sleep(Duration::from_millis(12));
    }

    assert!(
        wait_until(Duration::from_secs(5), || {
            bob.video_count() >= 3 && video_tap.count() >= 3
        }),
        "expected bob (got {}) and video tap (got {}) to receive Alice's live VP8 video",
        bob.video_count(),
        video_tap.count()
    );

    // Revoke Alice's camera: Bob must stop receiving video packets.
    voice.revoke_video("alice", SLOT_CAM);
    std::thread::sleep(Duration::from_millis(50));
    let bob_vid_before = bob.video_count();
    for i in 0u16..10 {
        let pkt = make_vp8_keyframe(400 + i, 90_000 + u32::from(i) * 3000, 640, 360, 100 + i);
        let _ = alice.video_tx.write_rtp_packet(&pkt);
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(
        bob.video_count(),
        bob_vid_before,
        "revoked video publication must not deliver further frames to Bob"
    );

    voice.remove_tap("rec-ch1");
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn late_viewer_probes_bandwidth_and_a_stalled_receiver_can_be_replaced() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let voice = Voice::new(Arc::clone(&engine), Router::new());
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(50),
        Duration::from_secs(2),
    );
    let clients_map = Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));
    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    for client in [&alice, &bob] {
        clients_map
            .lock()
            .unwrap()
            .insert(client.id.clone(), Arc::clone(&client.pc));
        voice.join_channel(&client.id, 1);
        client.connect_to(&voice);
    }
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));
    let bob_srv = engine.peer_connection("bob").expect("bob's server peer");
    assert!(wait_until(Duration::from_secs(5), || {
        bob_srv.connection_state() == ConnectionState::Connected
            && bob_srv.signaling_state() == SignalingState::Stable
    }));

    let probes = Arc::new(Mutex::new(Vec::<i64>::new()));
    let seen = Arc::clone(&probes);
    bob_srv
        .pacer()
        .set_start_video_probe(Arc::new(move |demand| {
            seen.lock().unwrap().push(demand);
            true
        }));

    let generation = voice
        .publish_video("alice", SLOT_CAM, 0, true)
        .expect("publish");
    let mut seq = 0u16;
    let mut send = |frames: u16| {
        for _ in 0..frames {
            seq += 1;
            let ts = u32::from(seq) * 1800;
            let _ = alice
                .video_tx
                .write_rtp_packet(&make_vp8_keyframe(seq, ts, 640, 360, seq));
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    // The probe needs a measured rate, so the publisher runs before anybody watches.
    send(30);
    assert!(probes.lock().unwrap().is_empty(), "nobody watches yet");

    let session = voice.video_watch_session("bob");
    assert!(
        voice
            .watch_video("bob", "alice", SLOT_CAM, generation, 1, session, true)
            .expect("watch")
    );
    send(20);
    assert!(wait_until(Duration::from_secs(5), || bob.video_count() > 5));
    let demands = probes.lock().unwrap().clone();
    assert_eq!(demands.len(), 1, "the probe runs once: {demands:?}");
    assert!(demands[0] > 0);

    let reset = |generation, session, revision| {
        voice.reset_stream_receiver("bob", "alice", SLOT_CAM, generation, session, revision)
    };
    for (g, s, r) in [
        (generation + 1, session, 1),
        (generation, session + 1, 1),
        (generation, session, 2),
        (0, session, 1),
    ] {
        assert_eq!(reset(g, s, r), Err(ReceiverRecoveryError::WatchUnavailable));
    }
    assert!(wait_until(Duration::from_secs(5), || {
        bob_srv.signaling_state() == SignalingState::Stable
    }));
    let old_video: Vec<u32> = bob
        .received_video
        .lock()
        .unwrap()
        .iter()
        .map(|p| p.header.ssrc)
        .collect();
    reset(generation, session, 1).expect("recoverable");
    // Refused while the replacement negotiates, and by the cooldown after it.
    assert!(reset(generation, session, 1).is_err());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        reset(generation, session, 1),
        Err(ReceiverRecoveryError::LimitReached)
    );
    send(20);
    assert!(
        wait_until(Duration::from_secs(5), || {
            bob.received_video
                .lock()
                .unwrap()
                .iter()
                .any(|p| !old_video.contains(&p.header.ssrc))
        }),
        "video must resume on the replacement output"
    );

    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn receiver_reset_is_refused_when_the_viewer_answered_inactive() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let voice = Voice::new(Arc::clone(&engine), Router::new());
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(50),
        Duration::from_secs(2),
    );
    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    let answers = Arc::new(AtomicUsize::new(0));
    let (seen, v_weak, bob_pc) = (
        Arc::clone(&answers),
        Arc::downgrade(&voice),
        Arc::clone(&bob.pc),
    );
    voice.set_offer_sender(Some(Arc::new(move |client_id: &str, offer: &str| {
        let (Some(voice), true) = (v_weak.upgrade(), client_id == "bob") else {
            return Ok(());
        };
        let answer = bob_pc.handle_offer(offer).map_err(|e| e.to_string())?;
        // Bob wants to receive nothing.
        let answer = answer
            .replace("a=recvonly", "a=inactive")
            .replace("a=sendrecv", "a=sendonly");
        voice
            .handle_answer(client_id, &answer)
            .map_err(|e| e.to_string())?;
        seen.fetch_add(1, Ordering::AcqRel);
        Ok(())
    })));
    for client in [&alice, &bob] {
        voice.join_channel(&client.id, 1);
        client.connect_to(&voice);
    }
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));
    let bob_srv = engine.peer_connection("bob").expect("bob's server peer");
    let generation = voice
        .publish_video("alice", SLOT_CAM, 0, true)
        .expect("publish");
    for seq in 1..=10u16 {
        let packet = make_vp8_keyframe(seq, u32::from(seq) * 1800, 640, 360, seq);
        let _ = alice.video_tx.write_rtp_packet(&packet);
        std::thread::sleep(Duration::from_millis(20));
    }
    let session = voice.video_watch_session("bob");
    assert!(
        voice
            .watch_video("bob", "alice", SLOT_CAM, generation, 1, session, true)
            .expect("watch")
    );
    assert!(wait_until(Duration::from_secs(5), || {
        answers.load(Ordering::Acquire) > 0 && bob_srv.signaling_state() == SignalingState::Stable
    }));
    // No attempt is spent, so the answer never becomes "limit reached".
    for _ in 0..5 {
        assert_eq!(
            voice.reset_stream_receiver("bob", "alice", SLOT_CAM, generation, session, 1),
            Err(ReceiverRecoveryError::NoActiveNegotiatedOutput)
        );
    }
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn live_loopback_echo_and_whisper_isolation() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(50),
        Duration::from_secs(2),
    );
    voice.set_echo_channel(2);

    let clients_map: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));

    let echo_peer = LoopbackClient::new("echo1");
    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    let carol = LoopbackClient::new("carol");
    {
        let mut map = clients_map.lock().unwrap();
        map.insert("echo1".to_owned(), Arc::clone(&echo_peer.pc));
        map.insert("alice".to_owned(), Arc::clone(&alice.pc));
        map.insert("bob".to_owned(), Arc::clone(&bob.pc));
        map.insert("carol".to_owned(), Arc::clone(&carol.pc));
    }

    // Echo tap on channel 2 must NEVER receive echo audio!
    let echo_tap = RecordingTap::new();
    voice.add_tap(
        2,
        "rec-echo",
        Some(Arc::clone(&echo_tap) as Arc<dyn TrackWriter>),
        None,
    );

    voice.join_channel("echo1", 2);
    voice.join_channel("alice", 1);
    voice.join_channel("bob", 1);
    voice.join_channel("carol", 3);

    echo_peer.connect_to(&voice);
    alice.connect_to(&voice);
    bob.connect_to(&voice);
    carol.connect_to(&voice);

    assert!(echo_peer.wait_connected(Duration::from_secs(10)));
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));
    assert!(carol.wait_connected(Duration::from_secs(10)));

    // 1. Echo peer sends audio -> receives its own audio back, tap gets 0, Alice gets 0.
    for i in 0u16..15 {
        let pkt = make_opus_packet(10 + i, 960 * u32::from(i), &[0xaa, 0xbb, i as u8], None);
        let _ = echo_peer.audio_tx.write_rtp_packet(&pkt);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        wait_until(Duration::from_secs(5), || echo_peer.audio_count() >= 5),
        "echo peer must hear its own audio back over DTLS/SRTP"
    );
    assert_eq!(
        echo_tap.count(),
        0,
        "echo audio must never reach recorder taps"
    );
    assert_eq!(
        alice.audio_count(),
        0,
        "echo audio must never leak to other channels"
    );

    // 2. Alice whispers to Carol (channel 3) -> Carol hears Alice, Bob (channel 1) does NOT!
    voice.set_whisper("alice", &["carol"], &[], true);
    assert_eq!(voice.whisper_targets("alice"), vec!["carol".to_owned()]);
    // Allow whisper renegotiation offer to Carol to settle.
    std::thread::sleep(Duration::from_millis(250));

    let bob_before = bob.audio_count();
    for i in 0u16..20 {
        let pkt = make_opus_packet(
            500 + i,
            48_000 + 960 * u32::from(i),
            &[0x11, 0x22, i as u8],
            None,
        );
        let _ = alice.audio_tx.write_rtp_packet(&pkt);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        wait_until(Duration::from_secs(5), || carol.audio_count() >= 5),
        "carol must receive alice's cross-channel whisper (got {})",
        carol.audio_count()
    );
    assert_eq!(
        bob.audio_count(),
        bob_before,
        "bob in alice's channel must not hear alice's private whisper to carol"
    );

    echo_peer.close();
    alice.close();
    bob.close();
    carol.close();
    voice.close();
}

#[test]
fn signaling_security_budgets_native_peer_video_limits_and_udp_tap() {
    let engine = Engine::new_with_media_policy(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
        VideoBounds {
            width: 1280,
            height: 720,
        },
        MediaPolicy { e2ee: true },
    )
    .expect("e2ee bounded engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));

    // Per-channel Opus FMTP rewriting (music channel).
    voice.set_channel_audio_lookup(Some(Arc::new(|ch| {
        if ch == 10 {
            ChannelAudio {
                bitrate: 128_000,
                stereo: true,
                fec: true,
                dtx: false,
            }
        } else {
            ChannelAudio::default()
        }
    })));
    voice.join_channel("alice", 10);

    let alice = LoopbackClient::new("alice");
    let offer = alice.pc.create_offer().expect("offer");
    let answer = voice
        .handle_offer("alice", &offer, None)
        .expect("voice handle_offer");
    assert!(
        answer.contains("maxaveragebitrate=128000") && answer.contains("stereo=1"),
        "expected Opus FMTP rewrite in music channel answer"
    );

    // Native peer rejects mic/cam slot declarations with PeerError::NativeSlot.
    let mut bad_slots = HashMap::new();
    bad_slots.insert("track-1".to_owned(), SLOT_MIC.to_owned());
    assert_eq!(
        voice.handle_native_offer("alice", &offer, &bad_slots, None),
        Err(PeerError::NativeSlot)
    );

    // Native peer accepts screen + screenaudio declarations with matching msid.
    let native_client = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("native client engine");
    let native_pc = native_client.new_peer_connection("alice-native").unwrap();
    let screen_track = native_pc
        .add_track(
            "native-screen-stream",
            "native-screen-vid",
            true,
            RtpCodecCapability {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90_000,
                ..RtpCodecCapability::default()
            },
            false,
        )
        .unwrap();
    let screen_audio_track = native_pc
        .add_track(
            "native-audio-stream",
            "native-screen-aud",
            false,
            RtpCodecCapability {
                mime_type: MIME_TYPE_OPUS.to_owned(),
                clock_rate: 48_000,
                channels: 2,
                ..RtpCodecCapability::default()
            },
            false,
        )
        .unwrap();
    let native_offer = native_pc.create_offer().unwrap();
    let mut native_slots = HashMap::new();
    native_slots.insert(screen_track.track_id().to_owned(), SLOT_SCREEN.to_owned());
    native_slots.insert(
        screen_audio_track.track_id().to_owned(),
        SLOT_SCREEN_AUDIO.to_owned(),
    );
    let native_answer = voice
        .handle_native_offer("alice", &native_offer, &native_slots, None)
        .expect("valid native offer");
    assert!(native_answer.contains("m=video"));
    assert!(native_answer.contains("m=audio"));

    // Runtime video limits coordination across engine + router.
    voice
        .set_video_limits(
            2_500_000,
            VideoBounds {
                width: 1920,
                height: 1080,
            },
        )
        .expect("set_video_limits");
    assert_eq!(
        engine.video_bounds(),
        VideoBounds {
            width: 1920,
            height: 1080
        }
    );
    let (bps, policy) = router.video_limits();
    assert_eq!(bps, 2_500_000);
    assert_eq!(
        policy.bounds,
        VideoBounds {
            width: 1920,
            height: 1080
        }
    );

    // RemoteIcePolicy blocks SSRF metadata/private targets when loopback=false.
    let strict_policy = RemoteIcePolicy::new(&[], false).unwrap();
    assert!(!strict_policy.permits("169.254.169.254".parse().unwrap()));
    assert!(!strict_policy.permits("127.0.0.1".parse().unwrap()));
    assert!(!strict_policy.permits("10.0.0.1".parse().unwrap()));

    // UDP loopback tap matching noxa-recorder::Tap wire contract.
    let recv_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    recv_sock
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let recv_port = recv_sock.local_addr().unwrap().port();

    struct LoopbackUdpTap {
        sock: UdpSocket,
        dst: SocketAddr,
        sent: AtomicUsize,
    }
    impl TrackWriter for LoopbackUdpTap {
        fn write_rtp(&self, pkt: &RtpPacket) -> Result<(), MediaWriteError> {
            let raw = pkt.marshal().map_err(|e| Box::new(e) as MediaWriteError)?;
            self.sock
                .send_to(&raw, self.dst)
                .map_err(|e| Box::new(e) as MediaWriteError)?;
            self.sent.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }
    }
    let udp_tap = Arc::new(LoopbackUdpTap {
        sock: UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap(),
        dst: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, recv_port)),
        sent: AtomicUsize::new(0),
    });
    voice.add_tap(
        10,
        "rec-udp",
        Some(Arc::clone(&udp_tap) as Arc<dyn TrackWriter>),
        None,
    );
    let sample_pkt = make_opus_packet(42, 9600, &[1, 2, 3, 4], None);
    let forwarded = router.forward_rtp("alice", SLOT_MIC, &sample_pkt);
    assert_eq!(forwarded, 1);
    let mut buf = [0u8; 1500];
    let (n, _) = recv_sock.recv_from(&mut buf).expect("udp tap packet");
    let decoded = RtpPacket::unmarshal(&buf[..n]).expect("valid RTP packet on UDP tap");
    assert_eq!(decoded.header.sequence_number, 42);
    assert_eq!(decoded.payload, vec![1, 2, 3, 4]);

    voice.remove_tap("rec-udp");
    native_pc.close();
    native_client.close();
    alice.close();
    voice.close();
}

#[test]
fn live_loopback_per_peer_unshared_udp_and_offer_collision() {
    // Non-shared UDP mode (empty udp_addr: each peer binds its own socket) with
    // explicit RemoteIcePolicy CIDR allowlisting for loopback.
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            allowed_remote_cidrs: vec!["127.0.0.1/32".to_owned()],
            ..NetworkConfig::default()
        },
    )
    .expect("unshared udp engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(10),
        Duration::from_millis(20),
        Duration::from_secs(2),
    );
    // Capture server-initiated renegotiation offer without answering it yet so
    // the server peer stays in HaveLocalOffer.
    let captured_srv_offer: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let cap_clone = Arc::clone(&captured_srv_offer);
    voice.set_offer_sender(Some(Arc::new(move |_cid: &str, sdp: &str| {
        let mut g = cap_clone.lock().unwrap();
        if g.is_none() {
            *g = Some(sdp.to_owned());
        }
        Ok(())
    })));

    voice.join_channel("p1", 5);
    let p1 = LoopbackClient::new("p1");
    p1.connect_to(&voice);
    assert!(p1.wait_connected(Duration::from_secs(10)));

    // Verify GCC BWE target bitrate is initialized (>0) on live peer.
    let srv_p1 = engine.peer_connection("p1").expect("srv p1");
    assert!(srv_p1.target_bitrate_bps() > 0);

    // Join a second member -> triggers debounced server renegotiation offer to p1,
    // transitioning srv_p1 to HaveLocalOffer.
    voice.join_channel("p2", 5);
    assert!(
        wait_until(Duration::from_secs(3), || {
            captured_srv_offer.lock().unwrap().is_some()
        }),
        "expected server renegotiation offer after p2 joined"
    );
    let srv_offer = captured_srv_offer.lock().unwrap().clone().unwrap();

    // Crossing client offer while server offer is unanswered -> OfferCollision!
    let crossing_offer = p1.pc.local_description().expect("p1 local offer");
    assert_eq!(
        voice.handle_offer("p1", &crossing_offer, None),
        Err(PeerError::OfferCollision)
    );

    // Resolve glare by having client answer the server offer.
    let p1_answer = p1
        .pc
        .handle_offer(&srv_offer)
        .expect("client answers server offer");
    voice
        .handle_answer("p1", &p1_answer)
        .expect("voice handles answer");

    p1.close();
    voice.close();
}

#[test]
fn c1_whisper_on_then_off_restores_mic_and_video() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(40),
        Duration::from_secs(2),
    );

    let clients_map: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));

    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    let carol = LoopbackClient::new("carol");
    {
        let mut map = clients_map.lock().unwrap();
        map.insert("alice".to_owned(), Arc::clone(&alice.pc));
        map.insert("bob".to_owned(), Arc::clone(&bob.pc));
        map.insert("carol".to_owned(), Arc::clone(&carol.pc));
    }

    voice.join_channel("alice", 1);
    voice.join_channel("bob", 1);
    voice.join_channel("carol", 3);

    alice.connect_to(&voice);
    bob.connect_to(&voice);
    carol.connect_to(&voice);
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));
    assert!(carol.wait_connected(Duration::from_secs(10)));

    // Toggle whisper ON -> Carol hears Alice, Bob does not.
    voice.set_whisper("alice", &["carol"], &[], true);
    std::thread::sleep(Duration::from_millis(200));
    for i in 0u16..15 {
        let pkt = make_opus_packet(10 + i, 960 * u32::from(i), &[0x11, i as u8], None);
        let _ = alice.audio_tx.write_rtp_packet(&pkt);
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(wait_until(Duration::from_secs(5), || carol.audio_count() >= 3));
    let bob_during_whisper = bob.audio_count();

    // Toggle whisper OFF -> Bob MUST receive Alice's normal mic AND watched video!
    voice.set_whisper("alice", &[], &[], false);
    std::thread::sleep(Duration::from_millis(200));

    let pub_gen = voice
        .publish_video("alice", SLOT_CAM, 0, true)
        .expect("publish alice cam");
    let bob_sess = voice.video_watch_session("bob");
    voice
        .watch_video("bob", "alice", SLOT_CAM, pub_gen, 1, bob_sess, true)
        .expect("bob watches alice cam");

    for i in 0u16..20 {
        let apkt = make_opus_packet(200 + i, 48_000 + 960 * u32::from(i), &[0x22, i as u8], None);
        let _ = alice.audio_tx.write_rtp_packet(&apkt);
        let vpkt = if i == 0 || i == 5 {
            make_vp8_keyframe(300 + i, 90_000 + u32::from(i) * 3000, 640, 360, 10 + i)
        } else {
            make_vp8_delta(300 + i, 90_000 + u32::from(i) * 3000, 10 + i)
        };
        let _ = alice.video_tx.write_rtp_packet(&vpkt);
        std::thread::sleep(Duration::from_millis(10));
    }

    assert!(
        wait_until(Duration::from_secs(5), || {
            bob.audio_count() >= bob_during_whisper + 5 && bob.video_count() >= 3
        }),
        "after whisper OFF, bob must receive both mic audio (got {}, before {}) and video (got {})",
        bob.audio_count(),
        bob_during_whisper,
        bob.video_count()
    );

    alice.close();
    bob.close();
    carol.close();
    voice.close();
}

#[test]
fn c1_screen_audio_requires_active_screen_watch_and_stops_on_revoke() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(15),
        Duration::from_millis(30),
        Duration::from_secs(2),
    );

    let clients_map: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));

    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    {
        let mut map = clients_map.lock().unwrap();
        map.insert("alice".to_owned(), Arc::clone(&alice.pc));
        map.insert("bob".to_owned(), Arc::clone(&bob.pc));
    }

    // Declare screen + screenaudio slots for Alice so Bob gets a screenaudio output track.
    let mut slots = HashMap::new();
    slots.insert(alice.audio_tx.track_id().to_owned(), SLOT_MIC.to_owned());
    slots.insert(alice.video_tx.track_id().to_owned(), SLOT_CAM.to_owned());
    slots.insert("alice-screen-vid".to_owned(), SLOT_SCREEN.to_owned());
    slots.insert("alice-screen-aud".to_owned(), SLOT_SCREEN_AUDIO.to_owned());
    voice.declare_track_slots("alice", &slots);

    voice.join_channel("alice", 1);
    voice.join_channel("bob", 1);
    alice.connect_to(&voice);
    // Re-declare screen + screenaudio after connect_to (which only declares mic/cam).
    voice.declare_track_slots("alice", &slots);
    bob.connect_to(&voice);
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));
    std::thread::sleep(Duration::from_millis(250));

    // 1. Before Bob watches Alice's screen: screenaudio MUST be blocked.
    for i in 0u16..10 {
        let pkt = make_opus_packet(10 + i, 960 * u32::from(i), &[0xaa, i as u8], None);
        let sent = router.forward_rtp("alice", SLOT_SCREEN_AUDIO, &pkt);
        assert_eq!(sent, 0, "unwatched subscriber must not receive screenaudio");
    }
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(bob.audio_count(), 0);

    // 2. Alice publishes SLOT_SCREEN and Bob watches it -> screenaudio delivered.
    let pub_gen = voice
        .publish_video("alice", SLOT_SCREEN, 0, true)
        .expect("publish screen");
    let bob_sess = voice.video_watch_session("bob");
    voice
        .watch_video("bob", "alice", SLOT_SCREEN, pub_gen, 1, bob_sess, true)
        .expect("bob watches screen");

    for i in 0u16..15 {
        let pkt = make_opus_packet(100 + i, 48_000 + 960 * u32::from(i), &[0xbb, i as u8], None);
        let _ = router.forward_rtp("alice", SLOT_SCREEN_AUDIO, &pkt);
        std::thread::sleep(Duration::from_millis(8));
    }
    assert!(
        wait_until(Duration::from_secs(5), || bob.audio_count() >= 5),
        "watching subscriber must receive screenaudio (got {})",
        bob.audio_count()
    );

    // 3. Revoke SLOT_SCREEN -> screenaudio MUST immediately stop.
    voice.revoke_video("alice", SLOT_SCREEN);
    std::thread::sleep(Duration::from_millis(80));
    let bob_before = bob.audio_count();
    for i in 0u16..10 {
        let pkt = make_opus_packet(300 + i, 96_000 + 960 * u32::from(i), &[0xcc, i as u8], None);
        let sent = router.forward_rtp("alice", SLOT_SCREEN_AUDIO, &pkt);
        assert_eq!(sent, 0, "revoked screen publication must block screenaudio");
    }
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(bob.audio_count(), bob_before);

    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn c1_async_scoped_tap_commit_rejects_after_echo_activation_and_watch_revocation() {
    struct QueuedScopedTap {
        queued: Mutex<Vec<(RtpPacket, MediaDelivery, MediaCommit)>>,
        committed: AtomicUsize,
    }
    impl TrackWriter for QueuedScopedTap {
        fn write_rtp(&self, _pkt: &RtpPacket) -> Result<(), MediaWriteError> {
            Ok(())
        }
    }
    impl ScopedTrackWriter for QueuedScopedTap {
        fn write_media(
            &self,
            pkt: &RtpPacket,
            delivery: MediaDelivery,
            commit: MediaCommit,
        ) -> Result<(), MediaWriteError> {
            self.queued
                .lock()
                .unwrap()
                .push((pkt.clone(), delivery, commit));
            Ok(())
        }
    }

    let router = Router::new();
    let tap = Arc::new(QueuedScopedTap {
        queued: Mutex::new(Vec::new()),
        committed: AtomicUsize::new(0),
    });
    router.add_scoped_output("tap-1", Arc::clone(&tap) as Arc<dyn ScopedTrackWriter>);
    router.join_channel(1, "tap-1");
    router.join_channel(1, "alice");

    // Queue an audio packet while Alice is in normal channel 1.
    let pkt = make_opus_packet(1, 960, &[1, 2, 3], None);
    assert_eq!(router.forward_rtp("alice", SLOT_MIC, &pkt), 1);

    // Now activate Echo on channel 1 BEFORE the async tap invokes its queued MediaCommit!
    router.set_echo_channel(1);
    let queued = std::mem::take(&mut *tap.queued.lock().unwrap());
    assert_eq!(queued.len(), 1);
    for (_, _, commit) in queued {
        let _ = commit(&mut || {
            tap.committed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    }
    assert_eq!(
        tap.committed.load(Ordering::SeqCst),
        0,
        "MediaCommit MUST dynamically reject packet queued before Echo activation"
    );

    // Also test dynamic policy-revision rejection for queued video scoped tap commit.
    let vtap = Arc::new(QueuedScopedTap {
        queued: Mutex::new(Vec::new()),
        committed: AtomicUsize::new(0),
    });
    router.set_echo_channel(0);
    router.add_scoped_video_output("vtap-1", Arc::clone(&vtap) as Arc<dyn ScopedTrackWriter>);
    router.join_channel(2, "vtap-1");
    router.join_channel(2, "bob");
    let vpkt = make_vp8_keyframe(10, 3000, 640, 360, 1);
    assert_eq!(router.forward_video("bob", SLOT_CAM, "", &vpkt), 1);

    // Bump video policy revision BEFORE invoking queued MediaCommit!
    router
        .set_video_limits(
            1_000_000,
            VideoBounds {
                width: 640,
                height: 360,
            },
        )
        .expect("set_video_limits");
    let vqueued = std::mem::take(&mut *vtap.queued.lock().unwrap());
    assert_eq!(vqueued.len(), 1);
    for (_, _, commit) in vqueued {
        let _ = commit(&mut || {
            vtap.committed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
    }
    assert_eq!(
        vtap.committed.load(Ordering::SeqCst),
        0,
        "MediaCommit MUST dynamically reject video packet queued before policy revision change"
    );
}

struct MockVideoReader {
    track_id: String,
    rid: String,
    ssrc: u32,
    codec: RtpCodecParameters,
    packets: Mutex<std::collections::VecDeque<RtpPacket>>,
    eof: Arc<AtomicBool>,
}

impl TrackReader for MockVideoReader {
    fn read_rtp(&self) -> Option<RtpPacket> {
        loop {
            if let Some(pkt) = self.packets.lock().unwrap().pop_front() {
                return Some(pkt);
            }
            if self.eof.load(Ordering::Acquire) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn track_id(&self) -> &str {
        &self.track_id
    }
}

impl VideoTrackReader for MockVideoReader {
    fn rid(&self) -> &str {
        &self.rid
    }
    fn ssrc(&self) -> u32 {
        self.ssrc
    }
    fn codec(&self) -> RtpCodecParameters {
        self.codec.clone()
    }
}

#[test]
fn c2_h264_live_codec_upgrade_and_fanout() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(15),
        Duration::from_millis(30),
        Duration::from_secs(2),
    );

    let clients_map: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));

    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    {
        let mut map = clients_map.lock().unwrap();
        map.insert("alice".to_owned(), Arc::clone(&alice.pc));
        map.insert("bob".to_owned(), Arc::clone(&bob.pc));
    }

    voice.join_channel("alice", 1);
    voice.join_channel("bob", 1);
    alice.connect_to(&voice);
    bob.connect_to(&voice);
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));

    // Declare a screen track slot for Alice's mock H.264 reader (separate from cam).
    let mut slots = HashMap::new();
    slots.insert(alice.audio_tx.track_id().to_owned(), SLOT_MIC.to_owned());
    slots.insert(alice.video_tx.track_id().to_owned(), SLOT_CAM.to_owned());
    slots.insert("h264-screen".to_owned(), SLOT_SCREEN.to_owned());
    voice.declare_track_slots("alice", &slots);
    std::thread::sleep(Duration::from_millis(200));

    // Bob declares H.264 capability in his watch so setVideoCodec upgrades Bob's output track.
    let pub_gen = voice
        .publish_video_with_formats("alice", SLOT_SCREEN, 0, true, "", &["vp8", "h264"], 0, 0)
        .expect("publish alice h264 screen");
    let bob_sess = voice.video_watch_session("bob");
    voice
        .watch_video_with_formats(
            "bob",
            "alice",
            SLOT_SCREEN,
            pub_gen,
            1,
            bob_sess,
            true,
            &["vp8", "h264"],
            0,
        )
        .expect("bob watches alice h264 screen");

    let h264_codec = RtpCodecParameters {
        capability: RtpCodecCapability {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f"
                .to_owned(),
            ..RtpCodecCapability::default()
        },
        payload_type: 102,
    };

    let make_h264_pkt = |seq: u16, ts: u32, marker: bool, payload: Vec<u8>| RtpPacket {
        header: RtpHeader {
            version: 2,
            marker,
            payload_type: 102,
            sequence_number: seq,
            timestamp: ts,
            ssrc: 0x7788_99aa,
            ..RtpHeader::default()
        },
        payload,
        padding_size: 0,
    };

    // First push one H.264 keyframe to trigger set_video_codec -> Bob track rebind + renegotiation.
    let mut initial_pkts = std::collections::VecDeque::new();
    initial_pkts.push_back(make_h264_pkt(1, 3000, false, vec![0x67, 0x42, 0x00, 0x1f])); // SPS
    initial_pkts.push_back(make_h264_pkt(2, 3000, false, vec![0x68, 0xce, 0x3c, 0x80])); // PPS
    initial_pkts.push_back(make_h264_pkt(3, 3000, true, vec![0x65, 0x88, 0x84, 0x01])); // IDR
    let mock1 = MockVideoReader {
        track_id: "h264-screen".to_owned(),
        rid: String::new(),
        ssrc: 0x7788_99aa,
        codec: h264_codec.clone(),
        packets: Mutex::new(initial_pkts),
        eof: Arc::new(AtomicBool::new(true)),
    };
    router.read_video_loop("alice", SLOT_SCREEN, &mock1);

    // Wait for renegotiation to install Bob's new H.264 track.
    std::thread::sleep(Duration::from_millis(250));

    // Now send another H.264 keyframe + P-frame while the track stays live!
    let mut second_pkts = std::collections::VecDeque::new();
    for k in 0u16..3 {
        let base = 10 + k * 4;
        let ts = 9000 + u32::from(k) * 3000;
        second_pkts.push_back(make_h264_pkt(base, ts, false, vec![0x67, 0x42, 0x00, 0x1f]));
        second_pkts.push_back(make_h264_pkt(
            base + 1,
            ts,
            false,
            vec![0x68, 0xce, 0x3c, 0x80],
        ));
        second_pkts.push_back(make_h264_pkt(
            base + 2,
            ts,
            true,
            vec![0x65, 0x88, 0x84, 0x02],
        ));
        second_pkts.push_back(make_h264_pkt(
            base + 3,
            ts + 1500,
            true,
            vec![0x41, 0x9a, 0x01, 0x02],
        ));
    }
    let eof2 = Arc::new(AtomicBool::new(false));
    let mock2 = Arc::new(MockVideoReader {
        track_id: "h264-screen".to_owned(),
        rid: String::new(),
        ssrc: 0x7788_99aa,
        codec: h264_codec,
        packets: Mutex::new(second_pkts),
        eof: Arc::clone(&eof2),
    });
    let r_clone = Arc::clone(&router);
    let m2_clone = Arc::clone(&mock2);
    let reader_handle = std::thread::spawn(move || {
        r_clone.read_video_loop("alice", SLOT_SCREEN, m2_clone.as_ref());
    });

    assert!(
        wait_until(Duration::from_secs(5), || bob.video_count() >= 4),
        "bob must receive Alice's live H.264 fanout after setVideoCodec rebind (got {})",
        bob.video_count()
    );
    eof2.store(true, Ordering::Release);
    let _ = reader_handle.join();

    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn c2_h265_multipacket_irap_and_rasl_sequence_continuity() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let router = Router::new();
    let voice = Voice::new(Arc::clone(&engine), Arc::clone(&router));
    voice.set_renegotiation_timings(
        Duration::from_millis(15),
        Duration::from_millis(30),
        Duration::from_secs(2),
    );

    let clients_map: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));

    let alice = LoopbackClient::new("alice");
    let bob = LoopbackClient::new("bob");
    {
        let mut map = clients_map.lock().unwrap();
        map.insert("alice".to_owned(), Arc::clone(&alice.pc));
        map.insert("bob".to_owned(), Arc::clone(&bob.pc));
    }

    voice.join_channel("alice", 1);
    voice.join_channel("bob", 1);
    alice.connect_to(&voice);
    bob.connect_to(&voice);
    assert!(alice.wait_connected(Duration::from_secs(10)));
    assert!(bob.wait_connected(Duration::from_secs(10)));

    let mut slots = HashMap::new();
    slots.insert(alice.audio_tx.track_id().to_owned(), SLOT_MIC.to_owned());
    slots.insert(alice.video_tx.track_id().to_owned(), SLOT_CAM.to_owned());
    slots.insert("h265-screen".to_owned(), SLOT_SCREEN.to_owned());
    voice.declare_track_slots("alice", &slots);
    std::thread::sleep(Duration::from_millis(200));

    let pub_gen = voice
        .publish_video_with_formats("alice", SLOT_SCREEN, 0, true, "", &["vp8", "h265"], 186, 0)
        .expect("publish h265");
    let bob_sess = voice.video_watch_session("bob");
    voice
        .watch_video_with_formats(
            "bob",
            "alice",
            SLOT_SCREEN,
            pub_gen,
            1,
            bob_sess,
            true,
            &["vp8", "h265"],
            186,
        )
        .expect("watch h265");

    let h265_codec = RtpCodecParameters {
        capability: RtpCodecCapability {
            mime_type: MIME_TYPE_H265.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: "profile-id=1;tier-flag=0;level-id=186;tx-mode=SRST".to_owned(),
            ..RtpCodecCapability::default()
        },
        payload_type: 116,
    };

    let make_hevc = |seq: u16, ts: u32, marker: bool, payload: Vec<u8>| RtpPacket {
        header: RtpHeader {
            version: 2,
            marker,
            payload_type: 116,
            sequence_number: seq,
            timestamp: ts,
            ssrc: 0x3344_5566,
            ..RtpHeader::default()
        },
        payload,
        padding_size: 0,
    };

    // Helper: 2-byte HEVC header (nal_type << 1, tid=1) + first payload byte.
    let nal = |kind: u8, b2: u8| vec![kind << 1, 1, b2, 0x11];
    // FU (type 49): header (49<<1, 1), FU header (S/E | nal_type), payload...
    let fu_start = |kind: u8| vec![49 << 1, 1, 0x80 | kind, 0x80, 0xaa];
    let fu_mid = |kind: u8| vec![49 << 1, 1, kind, 0xbb, 0xcc];
    let fu_end = |kind: u8| vec![49 << 1, 1, 0x40 | kind, 0xdd, 0xee];

    // Step 1: trigger set_video_codec to upgrade Bob's track to H.265.
    let mut warmup = std::collections::VecDeque::new();
    warmup.push_back(make_hevc(1, 3000, false, nal(32, 0x01)));
    warmup.push_back(make_hevc(2, 3000, false, nal(33, 0x01)));
    warmup.push_back(make_hevc(3, 3000, false, nal(34, 0x01)));
    warmup.push_back(make_hevc(4, 3000, true, nal(21, 0x80))); // CRA_NUT IRAP
    router.read_video_loop(
        "alice",
        SLOT_SCREEN,
        &MockVideoReader {
            track_id: "h265-screen".to_owned(),
            rid: String::new(),
            ssrc: 0x3344_5566,
            codec: h265_codec.clone(),
            packets: Mutex::new(warmup),
            eof: Arc::new(AtomicBool::new(true)),
        },
    );
    std::thread::sleep(Duration::from_millis(250));
    // Start a fresh watch epoch (revision 2) so Bob enters Step 2 as a fresh viewer
    // joining at a multi-packet CRA IRAP (so trailing RASL pictures must be dropped!).
    voice
        .watch_video_with_formats(
            "bob",
            "alice",
            SLOT_SCREEN,
            pub_gen,
            2,
            bob_sess,
            true,
            &["vp8", "h265"],
            186,
        )
        .expect("watch h265 rev 2");
    bob.received_video.lock().unwrap().clear();

    // Step 2: send multi-packet IRAP (5 pkts: VPS, SPS, PPS, CRA FU start, CRA FU end),
    // followed by multi-packet RASL (3 pkts: FU start/mid/end, NAL type 9 -> MUST be dropped ONCE),
    // followed by multi-packet TRAIL_R (2 pkts: FU start/end, NAL type 1 -> MUST continue contiguously!).
    let mut pkts = std::collections::VecDeque::new();
    // IRAP (seq 100..=104, ts 9000)
    pkts.push_back(make_hevc(100, 9000, false, nal(32, 0x01)));
    pkts.push_back(make_hevc(101, 9000, false, nal(33, 0x01)));
    pkts.push_back(make_hevc(102, 9000, false, nal(34, 0x01)));
    pkts.push_back(make_hevc(103, 9000, false, fu_start(21)));
    pkts.push_back(make_hevc(104, 9000, true, fu_end(21)));
    // Multi-packet RASL_R (NAL type 9, seq 105..=107, ts 12000) -> dropped for fresh viewer!
    pkts.push_back(make_hevc(105, 12000, false, fu_start(9)));
    pkts.push_back(make_hevc(106, 12000, false, fu_mid(9)));
    pkts.push_back(make_hevc(107, 12000, true, fu_end(9)));
    // Multi-packet TRAIL_R (NAL type 1, seq 108..=109, ts 15000) -> MUST arrive with seq 105, 106!
    pkts.push_back(make_hevc(108, 15000, false, fu_start(1)));
    pkts.push_back(make_hevc(109, 15000, true, fu_end(1)));

    let eof_h265 = Arc::new(AtomicBool::new(false));
    let mock_h265 = Arc::new(MockVideoReader {
        track_id: "h265-screen".to_owned(),
        rid: String::new(),
        ssrc: 0x3344_5566,
        codec: h265_codec,
        packets: Mutex::new(pkts),
        eof: Arc::clone(&eof_h265),
    });
    let r_clone = Arc::clone(&router);
    let m_clone = Arc::clone(&mock_h265);
    let h265_handle = std::thread::spawn(move || {
        r_clone.read_video_loop("alice", SLOT_SCREEN, m_clone.as_ref());
    });

    // Wait for all 7 forwarded packets (5 IRAP + 2 TRAIL_R; 3 RASL dropped).
    assert!(
        wait_until(Duration::from_secs(5), || bob.video_count() >= 7),
        "expected 7 H.265 packets (5 IRAP + 2 TRAIL_R), got {}",
        bob.video_count()
    );
    eof_h265.store(true, Ordering::Release);
    let _ = h265_handle.join();
    let received = bob.received_video.lock().unwrap().clone();
    assert_eq!(
        received.len(),
        7,
        "RASL unit must be dropped completely leaving exactly 7 packets"
    );
    // Verify strictly contiguous output RTP sequence numbers across the dropped 3-packet RASL unit!
    for w in received.windows(2) {
        assert_eq!(
            w[1].header.sequence_number,
            w[0].header.sequence_number.wrapping_add(1),
            "H.265 output sequence numbers must remain contiguous across multi-packet RASL drop: {:?}",
            received
                .iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>()
        );
    }

    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn h1_rejected_offer_with_new_ufrag_does_not_reset_ice_candidate_budget() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("engine");
    let srv_pc = engine.new_peer_connection("alice").expect("srv pc");
    let client = LoopbackClient::new("alice");

    let valid_offer = client.pc.create_offer().expect("valid offer");
    let _ = srv_pc.handle_offer(&valid_offer).expect("initial offer ok");

    // Exhaust the 64-candidate budget for the committed remote ICE ufrag
    // (accounting for any host candidates already embedded in valid_offer).
    let mut hit_limit = false;
    for i in 0..=MAX_REMOTE_ICE_CANDIDATES {
        let cand = format!(
            "candidate:{i} 1 udp 2122260223 127.0.0.1 {} typ host",
            30000 + i
        );
        match srv_pc.add_ice_candidate(&cand, Some("0"), Some(0)) {
            Ok(()) => {}
            Err(PeerError::TooManyIceCandidates) => {
                hit_limit = true;
                break;
            }
            Err(e) => panic!("unexpected error while exhausting candidate budget: {e}"),
        }
    }
    assert!(hit_limit, "expected candidate budget to be exhausted");

    // Send a PARSEABLE offer with a brand-new ice-ufrag (so offer_restarts_ice
    // returns true and enters the ICE-restart path!) that set_remote_description
    // rejects (invalid setup), and verify candidate budget stays exhausted.
    let current_ufrag = extract_sdp_ufrag(&srv_pc.remote_description().expect("remote desc"))
        .expect("current remote ufrag");
    let bad_offer = "v=0\r\n\
        o=invalid\r\n\
        s=-\r\n\
        t=0 0\r\n\
        a=ice-ufrag:brandnewufrag999\r\n\
        a=ice-pwd:brandnewpwd999999999999999\r\n\
        m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n\
        c=IN IP4 0.0.0.0\r\n\
        a=mid:0\r\n\
        a=sendrecv\r\n\
        a=rtpmap:111 opus/48000/2\r\n";
    assert!(
        offer_restarts_ice(bad_offer, &current_ufrag),
        "fixture must enter the ICE restart path"
    );
    assert!(
        srv_pc.handle_offer(bad_offer).is_err(),
        "invalid ICE-restart offer must be rejected by set_remote_description"
    );

    // Candidate budget must STILL be exhausted!
    assert_eq!(
        srv_pc.add_ice_candidate(
            "candidate:stillover 1 udp 2122260223 127.0.0.1 40001 typ host",
            Some("0"),
            Some(0),
        ),
        Err(PeerError::TooManyIceCandidates),
        "rejected offer with new ufrag must NOT reset remote ICE candidate budget"
    );

    client.close();
    engine.close();
}

#[test]
fn h4_voice_drop_no_timer_cycle_h5_unshared_bind_and_m2_cancel() {
    // H5: Unshared UDP engine binds 0.0.0.0:<port> (NOT hardcoded 127.0.0.1:<port>).
    let engine = Engine::new(&[], false).expect("default unshared engine");
    let pc = engine.new_peer_connection("p-unshared").expect("pc");
    assert!(
        pc.local_udp_addr().ip().is_unspecified(),
        "unshared UDP peer socket must bind 0.0.0.0, got {}",
        pc.local_udp_addr()
    );
    assert_ne!(pc.local_udp_addr().port(), 0);
    engine.close();

    // H4: Voice with active renegotiation timer drops cleanly (no strong Arc<Voice> cycle).
    let eng2 = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("eng2");
    let router2 = Router::new();
    let voice = Voice::new(Arc::clone(&eng2), Arc::clone(&router2));
    voice.set_renegotiation_timings(
        Duration::from_secs(60),
        Duration::from_secs(60),
        Duration::from_secs(60),
    );
    let _p = eng2.new_peer_connection("u1").expect("u1");
    voice.refresh_subscriber("u1"); // spawns a 60s timer capturing Weak<Voice>

    // M2: commit_video_limits honors pre-canceled CancelFlag without changing engine/router.
    let cancel = CancelFlag::new();
    cancel.cancel();
    assert!(
        voice
            .commit_video_limits(
                500_000,
                VideoBounds {
                    width: 640,
                    height: 360,
                },
                Some(&cancel),
                None,
                None::<fn() -> Result<(), PeerError>>,
            )
            .is_err()
    );
    assert_eq!(eng2.video_bounds(), VideoBounds::default());

    let weak = Arc::downgrade(&voice);
    drop(voice);
    assert!(
        weak.upgrade().is_none(),
        "Voice must drop cleanly when caller drops Arc<Voice> (no strong timer cycle)"
    );
}

#[test]
fn coderabbit_distinct_ssrcs_for_client_1_and_client_2_and_no_callback_cycle() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("engine");
    let router = Router::new();

    let pc1 = engine.new_peer_connection("client-1").expect("client-1");
    let pc2 = engine.new_peer_connection("client-2").expect("client-2");
    router.attach_peer("client-1", Arc::clone(&pc1));
    router.attach_peer("client-2", Arc::clone(&pc2));

    let opus = RtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.to_owned(),
        clock_rate: 48_000,
        channels: 2,
        ..RtpCodecCapability::default()
    };
    let t1 = pc1
        .add_track("s1", "t1", false, opus.clone(), true)
        .expect("t1");
    let t2 = pc2.add_track("s2", "t2", false, opus, true).expect("t2");
    assert_ne!(
        t1.ssrc(),
        t2.ssrc(),
        "client-1 and client-2 must never collide on SSRC"
    );
    assert_ne!(
        pc1.egress_binding_id(t1.ssrc()),
        pc2.egress_binding_id(t2.ssrc())
    );

    let reg = pc1.egress().expect("shared egress registry");
    let s1 = Arc::new(MediaEgressStream::new(Arc::clone(reg)));
    let s2 = Arc::new(MediaEgressStream::new(Arc::clone(reg)));
    reg.bind(&pc1.egress_binding_id(t1.ssrc()), Arc::clone(&s1))
        .expect("bind client-1");
    reg.bind(&pc2.egress_binding_id(t2.ssrc()), Arc::clone(&s2))
        .expect("bind client-2");

    // Verify detaching & closing breaks all Arc<PeerConnectionWrapper> callback cycles.
    let weak_pc1 = Arc::downgrade(&pc1);
    let weak_pc2 = Arc::downgrade(&pc2);
    drop(t1);
    drop(t2);
    router.detach_peer("client-1");
    router.detach_peer("client-2");
    engine.close_peer_connection("client-1");
    engine.close_peer_connection("client-2");
    drop(pc1);
    drop(pc2);
    assert!(
        weak_pc1.upgrade().is_none(),
        "client-1 PeerConnectionWrapper leaked via callback cycle"
    );
    assert!(
        weak_pc2.upgrade().is_none(),
        "client-2 PeerConnectionWrapper leaked via callback cycle"
    );
    engine.close();
}

#[test]
fn coderabbit_retired_egress_fails_closed_while_sender_removal_deferred() {
    let srv_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("srv engine");
    let cli_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("cli engine");

    let srv_pc = srv_engine.new_peer_connection("srv").expect("srv pc");
    let cli_pc = cli_engine.new_peer_connection("cli").expect("cli pc");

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

    // Server creates a managed video track bound in MediaEgressRegistry.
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

    // Negotiate SDP (server offers video so NACK is negotiated on the video sender).
    let offer = srv_pc.create_offer().expect("srv offer");
    let answer = cli_pc.handle_offer(&offer).expect("cli answer");
    srv_pc.handle_answer(&answer).expect("srv handle_answer");
    for c in srv_pc.local_candidates() {
        let _ = cli_pc.add_ice_candidate(&c.candidate, Some(&c.sdp_mid), Some(c.sdp_mline_index));
    }
    for c in cli_pc.local_candidates() {
        let _ = srv_pc.add_ice_candidate(&c.candidate, Some(&c.sdp_mid), Some(c.sdp_mline_index));
    }
    assert!(
        wait_until(Duration::from_secs(5), || {
            srv_pc.connection_state() == ConnectionState::Connected
                && cli_pc.connection_state() == ConnectionState::Connected
        }),
        "expected connected loopback peers"
    );

    // Send 2 ticketed packets so NackResponder caches them, and verify client receives them.
    let now = now_time();
    for seq in [100u16, 102u16] {
        let raw = RtpPacket {
            header: RtpHeader {
                version: 2,
                marker: true,
                payload_type: 96,
                sequence_number: seq,
                timestamp: u32::from(seq) * 3000,
                ssrc,
                ..RtpHeader::default()
            },
            payload: vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xe0, 0x00],
            padding_size: 0,
        };
        let ticket = MediaTicket {
            id: reg.ticket_id(),
            delivery: MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "bob".to_owned(),
                slot: SLOT_CAM.to_owned(),
                ..MediaDelivery::default()
            },
            ..MediaTicket::default()
        };
        let ticketed = egress.prepare(&raw, ticket, now).expect("prepare ticket");
        srv_video
            .write_rtp_packet(&ticketed)
            .expect("write primary packet");
    }
    assert!(
        wait_until(Duration::from_secs(3), || {
            received.lock().unwrap().len() >= 2
        }),
        "client should receive initial ticketed packets"
    );

    // Put server into HaveLocalOffer so remove_sender() is DEFERRED!
    let _reneg_offer = srv_pc.create_offer().expect("outstanding local offer");
    assert_eq!(srv_pc.signaling_state(), SignalingState::HaveLocalOffer);

    // Stop and retire egress, and defer sender removal.
    egress.stop();
    reg.retire(&binding_id, &egress);
    srv_pc.remove_sender(srv_video.sender_id());

    // Record baseline received count; now even if a raw packet write or cached
    // NACK retransmission hits EgressGuardInterceptor for this SSRC while the
    // sender is still alive in rtc, it MUST fail closed and emit nothing.
    std::thread::sleep(Duration::from_millis(50));
    let count_after_retire = received.lock().unwrap().len();

    let probe = RtpPacket {
        header: RtpHeader {
            version: 2,
            marker: true,
            payload_type: 96,
            sequence_number: 103,
            timestamp: 103 * 3000,
            ssrc,
            ..RtpHeader::default()
        },
        payload: vec![0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xe0, 0x00],
        padding_size: 0,
    };
    let _ = srv_video.write_rtp_packet(&probe);
    let _ = cli_pc.write_rtcp_pli(ssrc);
    std::thread::sleep(Duration::from_millis(200));

    assert_eq!(
        received.lock().unwrap().len(),
        count_after_retire,
        "retired egress stream must fail closed and drop all packets/retransmissions while sender removal is deferred"
    );

    cli_pc.close();
    srv_pc.close();
    cli_engine.close();
    srv_engine.close();
}

#[test]
fn a_returned_permission_brings_the_voice_back_without_a_rejoin() {
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let voice = Voice::new(Arc::clone(&engine), Router::new());
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(50),
        Duration::from_secs(2),
    );
    let clients: Arc<Mutex<HashMap<String, Arc<PeerConnectionWrapper>>>> = Arc::default();
    wire_renegotiation(&voice, Arc::clone(&clients));
    let peers = ["alice", "bob", "carol"].map(LoopbackClient::new);
    for peer in &peers {
        clients
            .lock()
            .unwrap()
            .insert(peer.id.clone(), Arc::clone(&peer.pc));
    }
    let [alice, bob, carol] = &peers;
    // Carol is outside the channel and hears alice only by whisper.
    for (peer, channel) in [(alice, 1), (bob, 1), (carol, 2)] {
        voice.join_channel(&peer.id, channel);
        peer.connect_to(&voice);
        assert!(peer.wait_connected(Duration::from_secs(10)), "{}", peer.id);
    }
    let generation = voice.publish_video("alice", SLOT_CAM, 0, true).unwrap();
    let session = voice.video_watch_session("bob");
    voice
        .watch_video("bob", "alice", SLOT_CAM, generation, 1, session, true)
        .unwrap();

    let mut seq = 0u16;
    let mut talk = |hears: &dyn Fn() -> bool, timeout: Duration| {
        let end = Instant::now() + timeout;
        while Instant::now() < end && !hears() {
            seq += 1;
            let _ = alice.audio_tx.write_rtp_packet(&make_opus_packet(
                seq,
                u32::from(seq) * 960,
                &[0xf8, 0xff, 0xfe],
                None,
            ));
            std::thread::sleep(Duration::from_millis(20));
        }
        hears()
    };
    let guard = |allowed: bool| {
        voice
            .router()
            .set_publisher_guard(Some(Arc::new(move |_| allowed)));
    };
    for (listener, whisper) in [(bob, false), (carol, true)] {
        voice
            .router()
            .set_whisper("alice", &["carol"], &[], whisper);
        assert!(talk(&|| listener.audio_count() > 3, Duration::from_secs(8)));
        guard(false);
        std::thread::sleep(Duration::from_millis(200));
        let silent = listener.audio_count();
        assert!(
            !talk(
                &|| listener.audio_count() > silent,
                Duration::from_millis(500)
            ),
            "{} hears a forbidden speaker",
            listener.id
        );
        guard(true);
        assert!(
            talk(
                &|| listener.audio_count() > silent + 3,
                Duration::from_secs(8)
            ),
            "{} stays deaf after the permission is back",
            listener.id
        );
    }
    let (watching, _) = voice.router().video_watch_pairs("bob");
    assert!(
        watching.is_empty(),
        "a forbidden watch must be asked for again"
    );

    for peer in &peers {
        peer.close();
    }
    voice.close();
}

/// A server with two clients that are connected in channel 1.
fn connected_clients() -> (Arc<Voice>, LoopbackClient, LoopbackClient) {
    let network = NetworkConfig {
        udp_addr: "127.0.0.1:0".to_owned(),
        ..NetworkConfig::default()
    };
    let engine = Engine::new_with_network(&[], false, network).expect("server engine");
    let voice = Voice::new(Arc::clone(&engine), Router::new());
    voice.set_renegotiation_timings(
        Duration::from_millis(20),
        Duration::from_millis(50),
        Duration::from_secs(2),
    );
    let clients_map = Arc::new(Mutex::new(HashMap::new()));
    wire_renegotiation(&voice, Arc::clone(&clients_map));
    let (alice, bob) = (LoopbackClient::new("alice"), LoopbackClient::new("bob"));
    for client in [&alice, &bob] {
        clients_map
            .lock()
            .unwrap()
            .insert(client.id.clone(), Arc::clone(&client.pc));
        voice.join_channel(&client.id, 1);
        client.connect_to(&voice);
        assert!(client.wait_connected(Duration::from_secs(10)));
        let peer = engine.peer_connection(&client.id).expect("server peer");
        assert!(wait_until(Duration::from_secs(5), || {
            peer.connection_state() == ConnectionState::Connected
        }));
    }
    (voice, alice, bob)
}

#[test]
fn a_watch_without_a_picture_asks_for_one_again() {
    let (voice, alice, bob) = connected_clients();
    let requests = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&requests);
    alice.pc.set_on_rtcp(Arc::new(move |rtcp| {
        if matches!(rtcp, InboundRtcp::Pli { .. } | InboundRtcp::Fir { .. }) {
            seen.fetch_add(1, Ordering::AcqRel);
        }
    }));
    let generation = voice.publish_video("alice", SLOT_CAM, 0, true).unwrap();
    let send = |range: std::ops::Range<u16>| {
        for seq in range {
            let packet = make_vp8_keyframe(seq, u32::from(seq) * 1800, 640, 360, seq);
            let _ = alice.video_tx.write_rtp_packet(&packet);
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    send(1..20);
    std::thread::sleep(Duration::from_millis(1_100));
    requests.store(0, Ordering::Release);

    // From here on the picture stands still: no packet asks for a keyframe.
    let session = voice.video_watch_session("bob");
    voice
        .watch_video("bob", "alice", SLOT_CAM, generation, 1, session, true)
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(8), || requests.load(Ordering::Acquire)
            >= 3),
        "asked {} times",
        requests.load(Ordering::Acquire)
    );

    // With a picture the requests end; the next one was due within 4 s.
    send(20..60);
    assert!(wait_until(Duration::from_secs(5), || bob.video_count() > 5));
    std::thread::sleep(Duration::from_millis(1_100));
    let asked = requests.load(Ordering::Acquire);
    std::thread::sleep(Duration::from_millis(4_500));
    assert_eq!(requests.load(Ordering::Acquire), asked);
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn voice_is_not_counted_in_the_video_estimate() {
    let (voice, alice, bob) = connected_clients();
    let id = bob
        .pc
        .local_description()
        .and_then(|sdp| find_ext_id(&sdp, TIMING_TRANSPORT_URI))
        .expect("transport-wide feedback is negotiated");
    for seq in 1..50u16 {
        let packet = make_opus_packet(seq, u32::from(seq) * 960, &[0xf8, 0xff, 0xfe], None);
        let _ = alice.audio_tx.write_rtp_packet(&packet);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(wait_until(Duration::from_secs(5), || bob.audio_count() > 5));
    for packet in bob.received_audio.lock().unwrap().iter() {
        assert!(packet.header.get_extension(id).is_none());
    }
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn listeners_get_the_capture_clock_of_the_speaker() {
    let (voice, alice, bob) = connected_clients();
    let sources = voice.router().source_timing();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&reports);
    bob.pc.set_on_rtcp(Arc::new(move |rtcp| {
        if let InboundRtcp::SenderReport { report, .. } = rtcp {
            seen.lock().unwrap().push(report);
        }
    }));
    let ssrc = microphone_ssrc(&alice);
    let mut arrived = false;
    let mut shifted = false;
    let start = Instant::now();
    // A speaker whose clock is one hour ahead of the server.
    let hour = 3_600u64 << 32;
    for seq in 1..600u16 {
        let packet = make_opus_packet(seq, u32::from(seq) * 960, &[0xf8, 0xff, 0xfe], None);
        let _ = alice.audio_tx.write_rtp_packet(&packet);
        std::thread::sleep(Duration::from_millis(20));
        if !arrived {
            arrived = sources.mapping("alice", ssrc, now_time()).is_some();
            if arrived {
                // Real reports come once a second, like those to the listener.
                // In step with them they would replace the shifted clock each time.
                let speaker = voice.engine().peer_connection("alice").unwrap();
                speaker.set_on_rtcp(Arc::new(|_| {}));
            }
            continue;
        }
        let now = now_time();
        let report = SenderReport {
            ssrc,
            ntp_time: server_ntp(now) + hour,
            rtp_time: u32::from(seq) * 960,
            packet_count: 0,
            octet_count: 0,
        };
        sources.observe_from("alice", u64::MAX, &report, 48_000, now);
        shifted = reports.lock().unwrap().iter().any(|report: &SenderReport| {
            ntp_duration(report.ntp_time, server_ntp(now) + hour).abs() < 5 * SECOND
                && report.packet_count > 0
        });
        if shifted {
            break;
        }
    }
    assert!(arrived, "the report of the speaker never arrived");
    assert!(
        shifted,
        "no report on the speaker's clock in {:?}",
        start.elapsed()
    );
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn a_native_share_reports_its_own_capture_clock() {
    let (voice, alice, bob) = connected_clients();
    let engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("native client engine");
    let pc = engine.new_peer_connection("alice-native").unwrap();
    let capability = |mime: &str, clock_rate, channels| RtpCodecCapability {
        mime_type: mime.to_owned(),
        clock_rate,
        channels,
        ..RtpCodecCapability::default()
    };
    let vp8 = capability(MIME_TYPE_VP8, 90_000, 0);
    let opus = capability(MIME_TYPE_OPUS, 48_000, 2);
    let screen = pc.add_track("s", "screen", true, vp8, false).unwrap();
    let sound = pc.add_track("a", "sound", false, opus, false).unwrap();
    let offer = pc.create_offer().unwrap();
    let slots = HashMap::from([
        (screen.track_id().to_owned(), SLOT_SCREEN.to_owned()),
        (sound.track_id().to_owned(), SLOT_SCREEN_AUDIO.to_owned()),
    ]);
    let client = Arc::clone(&pc);
    let answer = voice
        .handle_native_offer(
            "alice",
            &offer,
            &slots,
            Some(Arc::new(move |cand: &str, mid: &str, idx: u16| {
                let _ = client.add_ice_candidate(cand, Some(mid), Some(idx));
            })),
        )
        .expect("native offer");
    pc.handle_answer(&answer).unwrap();

    let sources = voice.router().source_timing();
    let ssrcs = [media_ssrc(&pc, "video"), media_ssrc(&pc, "audio")];
    let known = |ssrc: &u32| sources.mapping("alice", *ssrc, now_time()).is_some();
    let mut seq = 0u16;
    assert!(
        wait_until(Duration::from_secs(15), || {
            seq += 1;
            let ts = u32::from(seq);
            let picture = make_vp8_keyframe(seq, ts * 1800, 640, 360, seq);
            let _ = screen.write_rtp_packet(&picture);
            let voice = make_opus_packet(seq, ts * 960, &[0xf8, 0xff, 0xfe], None);
            let _ = sound.write_rtp_packet(&voice);
            ssrcs.iter().all(known)
        }),
        "no sender report of the native share was kept"
    );
    voice.close_native_peer("alice");
    assert!(!ssrcs.iter().any(known), "timing of a closed share is kept");
    pc.close();
    engine.close();
    alice.close();
    bob.close();
    voice.close();
}

/// The SSRC of the microphone track that `client` sends.
fn microphone_ssrc(client: &LoopbackClient) -> u32 {
    media_ssrc(&client.pc, "audio")
}

fn media_ssrc(pc: &PeerConnectionWrapper, kind: &str) -> u32 {
    let sdp = pc.local_description().expect("local description");
    let audio = sdp.split("m=").find(|m| m.starts_with(kind)).unwrap();
    let line = audio
        .lines()
        .find_map(|l| l.strip_prefix("a=ssrc:"))
        .unwrap();
    line.split(' ').next().unwrap().parse().unwrap()
}

/// Sends 20 ms of voice and a small picture at a time until `done`.
fn talk_and_film(alice: &LoopbackClient, seq: &mut u16, mut done: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        *seq += 1;
        let ts = u32::from(*seq);
        let voice = make_opus_packet(*seq, ts * 960, &[0xf8, 0xff, 0xfe], None);
        let _ = alice.audio_tx.write_rtp_packet(&voice);
        let picture = make_vp8_keyframe(*seq, ts * 1800, 640, 360, *seq);
        let _ = alice.video_tx.write_rtp_packet(&picture);
        std::thread::sleep(Duration::from_millis(20));
        if done() {
            return true;
        }
    }
    false
}

/// Alice's camera with bob watching, and the request to capture its timing.
fn filmed_clients() -> (
    Arc<Voice>,
    LoopbackClient,
    LoopbackClient,
    u64,
    StreamTimingRequest,
    u16,
) {
    let (voice, alice, bob) = connected_clients();
    let generation = voice.publish_video("alice", SLOT_CAM, 0, true).unwrap();
    let session = voice.video_watch_session("bob");
    voice
        .watch_video("bob", "alice", SLOT_CAM, generation, 1, session, true)
        .unwrap();
    let mut seq = 0;
    assert!(talk_and_film(&alice, &mut seq, || bob.video_count() > 10));
    let operator = voice.router().video_operator_diagnostics();
    let mut request = StreamTimingRequest {
        route: StreamRouteRequest {
            publisher_id: "alice".to_owned(),
            slot: SLOT_CAM.to_owned(),
            generation,
            ssrc: operator.publications[0].layers[0].ssrc,
            route_token: String::new(),
        },
        ..StreamTimingRequest::default()
    };
    let route = voice.router().stream_route(&request.route).expect("route");
    assert_eq!((route.channel_id, route.rid.as_str()), (1, ""));
    for end in [&route.local, &route.remote] {
        assert_eq!(end.address, "127.0.0.1");
        assert_eq!((end.protocol.as_str(), end.component), ("udp", 1));
    }
    request.route.route_token = "0".repeat(64);
    assert!(voice.router().stream_route(&request.route).is_err());
    request.route.route_token = route.route_token;
    request.peer_id = route.peer_id;
    request.ingress_started_at = route.ingress_started_at;
    (voice, alice, bob, session, request, seq)
}

#[test]
fn the_operator_sees_what_voice_and_video_really_do() {
    let (voice, alice, bob, session, request, mut seq) = filmed_clients();
    let router = voice.router();
    assert!(
        talk_and_film(&alice, &mut seq, || {
            !router.voice_receiver_reports("bob").is_empty()
        }),
        "no report about the voice"
    );
    let paths = router.voice_media_paths("bob");
    let reports = router.voice_receiver_reports("bob");
    assert_eq!((paths.len(), reports.len()), (1, 1));
    assert_eq!(paths[0].output_ssrc, reports[0].ssrc);
    let arriving = paths[0].ingress.as_ref().unwrap();
    assert_eq!(arriving.ssrc, microphone_ssrc(&alice));
    assert!(arriving.packets > 10 && arriving.jitter_ms > 0.0);

    let film = &router.video_operator_diagnostics().publications[0];
    let layer = &film.layers[0];
    assert!(layer.ingress.frames > 10 && layer.dispatch.is_some());
    let sent_back = film.upstream_feedback.as_ref().unwrap();
    assert!(sent_back.reports > 0 && sent_back.dispatch.unwrap().written > 0);
    assert_eq!(film.viewers.len(), 1);
    let viewer = &film.viewers[0];
    assert_eq!(viewer.connection_state, "connected");
    assert!(viewer.watching && viewer.output_active && viewer.session == session);
    assert!(viewer.pacer.unwrap().sent_packets > 0);
    let forwarded = viewer.forwarding.as_ref().unwrap();
    assert_eq!(forwarded.source_ssrc, layer.ssrc);
    assert!(forwarded.stage.frames > 10);

    let generation = request.route.generation;
    let member = router
        .stream_diagnostics("bob", "alice", SLOT_CAM, generation, session)
        .unwrap();
    assert!(member.forwarding.is_some() && member.layers.len() == 1);
    assert!(
        router
            .stream_diagnostics("bob", "alice", SLOT_CAM, generation, session + 1)
            .is_err()
    );
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn a_timing_capture_records_packets_and_reports() {
    let (voice, alice, bob, _, request, mut seq) = filmed_clients();
    let router = voice.router();
    assert!(router.stream_timing(&request, "read").is_err());
    let armed = router.stream_timing(&request, "arm").unwrap();
    assert_eq!(armed.reason, "recording");
    assert!(router.stream_timing(&request, "arm").is_err());
    assert!(
        talk_and_film(&alice, &mut seq, || {
            let now = router.stream_timing(&request, "read").unwrap();
            now.rtp_count > 20 && now.feedback_count > 3 && now.scope_checks > 0
        }),
        "{:?}",
        router.stream_timing(&request, "read")
    );
    router.stream_timing(&request, "stop").unwrap();
    assert!(wait_until(Duration::from_secs(5), || {
        router.stream_timing(&request, "read").unwrap().settled
    }));
    let done = router.stream_timing(&request, "read").unwrap();
    assert_eq!(done.reason, "operator_stopped");
    assert_eq!(done.end_route_matches, Some(true));
    let packets = done.rtp.unwrap();
    assert!(packets.iter().all(|p| p.ssrc == request.route.ssrc));
    assert!(packets.windows(2).all(|p| p[1].at_us >= p[0].at_us));
    let reports = done.feedback.unwrap();
    assert!(reports.iter().all(|r| r.write_ok == Some(true)));
    assert!(done.read_stages.unwrap().read_rtp.count > 10);
    alice.close();
    bob.close();
    voice.close();
}

#[test]
fn a_timing_capture_ends_with_its_stream() {
    let (voice, alice, bob, _, request, _) = filmed_clients();
    let router = voice.router();
    router.stream_timing(&request, "arm").unwrap();
    voice
        .publish_video("alice", SLOT_CAM, request.route.generation, false)
        .unwrap();
    std::thread::sleep(Duration::from_millis(1_200));
    router.stream_timing(&request, "stop").unwrap();
    let ended = router.stream_timing(&request, "read").unwrap();
    assert_eq!(ended.reason, "scope_changed");
    alice.close();
    bob.close();
    voice.close();
}

/// One listener in a channel, with every offer it got and what answers them.
struct Listener {
    voice: Arc<Voice>,
    client: LoopbackClient,
    offers: Arc<Mutex<Vec<(Instant, bool)>>>,
    answers: Arc<AtomicBool>,
}

const RENEG_TEST_DEBOUNCE: Duration = Duration::from_millis(50);
const RENEG_TEST_WINDOW: Duration = Duration::from_millis(1500);

impl Listener {
    /// "bob" is there from the start, and no earlier offer counts any more.
    fn new() -> Self {
        let engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: "127.0.0.1:0".to_owned(),
                ..NetworkConfig::default()
            },
        )
        .expect("server engine");
        let voice = Voice::new(engine, Router::new());
        voice.set_renegotiation_timings(
            RENEG_TEST_DEBOUNCE,
            RENEG_TEST_WINDOW,
            Duration::from_secs(8),
        );
        let client = LoopbackClient::new("alice");
        let offers = Arc::new(Mutex::new(Vec::new()));
        let answers = Arc::new(AtomicBool::new(true));
        let (pc, weak) = (Arc::clone(&client.pc), Arc::downgrade(&voice));
        let (seen, answering) = (Arc::clone(&offers), Arc::clone(&answers));
        voice.set_offer_sender(Some(Arc::new(move |_: &str, offer: &str| {
            let has_bob = offer.contains("bob");
            seen.lock().unwrap().push((Instant::now(), has_bob));
            if answering.load(Ordering::Acquire) {
                let answer = pc.handle_offer(offer).map_err(|e| e.to_string())?;
                if let Some(voice) = weak.upgrade() {
                    (voice.handle_answer("alice", &answer)).map_err(|e| e.to_string())?;
                }
            }
            Ok(())
        })));
        voice.join_channel("alice", 1);
        client.connect_to(&voice);
        assert!(client.wait_connected(Duration::from_secs(10)));
        voice.join_channel("bob", 1);
        let listener = Self {
            voice,
            client,
            offers,
            answers,
        };
        assert!(wait_until(Duration::from_secs(5), || listener.hears_bob()));
        listener.quiet();
        listener
    }

    /// What the last offer says.
    fn hears_bob(&self) -> bool {
        (self.offers.lock().unwrap().last()).is_some_and(|(_, bob)| *bob)
    }

    fn quiet(&self) {
        std::thread::sleep(RENEG_TEST_WINDOW * 2);
        self.offers.lock().unwrap().clear();
    }

    fn bob(&self, here: bool) {
        if here {
            self.voice.join_channel("bob", 1);
        } else {
            self.voice.leave_channel("bob", 1);
        }
    }

    fn count(&self) -> usize {
        self.offers.lock().unwrap().len()
    }

    fn close(self) {
        self.client.close();
        self.voice.close();
    }
}

#[test]
fn who_leaves_and_returns_is_announced_at_once_and_a_fourth_change_waits() {
    let listener = Listener::new();
    let started = Instant::now();
    listener.bob(false);
    assert!(wait_until(Duration::from_secs(1), || listener.count() == 1));
    assert!(!listener.hears_bob());
    listener.bob(true);
    assert!(wait_until(Duration::from_secs(5), || listener.count() == 2));
    assert!(listener.hears_bob());
    // The voice of somebody who returns often comes later than the debounce.
    listener.voice.refresh_subscriber("alice");
    assert!(wait_until(Duration::from_secs(5), || listener.count() == 3));
    let took = started.elapsed();
    assert!(took < RENEG_TEST_WINDOW / 2, "announced after {took:?}");

    // Three more changes: one offer with the last state, when the window allows it.
    for here in [false, true, false] {
        listener.bob(here);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(wait_until(Duration::from_secs(5), || listener.count() == 4));
    let between = {
        let offers = listener.offers.lock().unwrap();
        offers[3].0 - offers[0].0
    };
    assert!(between >= RENEG_TEST_WINDOW, "{between:?}");
    assert!(!listener.hears_bob());
    std::thread::sleep(RENEG_TEST_WINDOW * 2);
    assert_eq!(listener.count(), 4);
    listener.close();
}

#[test]
fn who_joins_and_leaves_all_the_time_stays_limited_and_the_last_state_arrives() {
    let listener = Listener::new();
    let started = Instant::now();
    let mut here = true;
    while started.elapsed() < RENEG_TEST_WINDOW * 3 {
        here = !here;
        listener.bob(here);
        // Longer than the debounce: only the window limits it.
        std::thread::sleep(RENEG_TEST_DEBOUNCE * 2);
    }
    listener.bob(false);
    std::thread::sleep(RENEG_TEST_WINDOW * 2);
    assert!(!listener.hears_bob());
    let offers = listener.offers.lock().unwrap().clone();
    assert!(offers.len() >= 4, "{}", offers.len());
    for four in offers.windows(4) {
        let took = four[3].0 - four[0].0;
        assert!(took >= RENEG_TEST_WINDOW, "four offers in {took:?}");
    }
    listener.close();
}

#[test]
fn changes_without_a_pause_do_not_put_the_offer_off() {
    let listener = Listener::new();
    let started = Instant::now();
    let mut here = true;
    while started.elapsed() < RENEG_TEST_WINDOW * 2 {
        here = !here;
        listener.bob(here);
        std::thread::sleep(RENEG_TEST_DEBOUNCE / 5);
    }
    let first = (listener.offers.lock().unwrap().first()).map(|(at, _)| *at - started);
    let late = RENEG_TEST_WINDOW + RENEG_TEST_DEBOUNCE * 4;
    assert!(first.is_some_and(|after| after < late), "{first:?}");
    listener.bob(false);
    std::thread::sleep(RENEG_TEST_WINDOW * 2);
    assert!(!listener.hears_bob());
    listener.close();
}

#[test]
fn no_second_offer_while_one_is_unanswered() {
    let listener = Listener::new();
    listener.answers.store(false, Ordering::Release);
    listener.bob(false);
    assert!(wait_until(Duration::from_secs(1), || listener.count() == 1));
    let offer = listener.voice.engine().peer_connection("alice").unwrap();
    let offer = offer.local_description().unwrap();
    listener.bob(true);
    std::thread::sleep(RENEG_TEST_WINDOW);
    assert_eq!(listener.count(), 1);

    listener.answers.store(true, Ordering::Release);
    let answer = listener.client.pc.handle_offer(&offer).unwrap();
    listener.voice.handle_answer("alice", &answer).unwrap();
    assert!(wait_until(Duration::from_secs(5), || listener.hears_bob()));
    listener.close();
}
