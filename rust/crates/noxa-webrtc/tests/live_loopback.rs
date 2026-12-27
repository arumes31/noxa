//! Live end-to-end WebRTC loopback integration tests using real `rtc` 0.21.5
//! (`crypto-aws-lc-rs`, zero `ring`) PeerConnections over real loopback UDP
//! sockets, driving `Engine`, `Router`, and `Voice` with real SDP offers,
//! answers, ICE candidates, DTLS handshakes, SRTP media, VAD, video watch
//! consent, echo/whisper isolation, and recorder taps.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_traffic::Counter;
use noxa_webrtc::{
    AUDIO_LEVEL_URI, ChannelAudio, ConnectionState, Engine, LocalTrack, MEDIA_OPUS_PAYLOAD_TYPE,
    MIME_TYPE_OPUS, MIME_TYPE_VP8, MediaPolicy, MediaWriteError, NetworkConfig,
    PeerConnectionWrapper, PeerError, RemoteIcePolicy, RemoteTrack, Router, RtpCodecCapability,
    RtpHeader, RtpPacket, SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, TrackWriter,
    VideoBounds, Voice,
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
        .and_then(|s| find_ext_id(&s, AUDIO_LEVEL_URI));

    for i in 0u16..20 {
        let pkt = make_opus_packet(
            100 + i,
            4800 + u32::from(i) * 960,
            &[0xf8, 0xff, 0xfe, i as u8],
            alice_ext_id.map(|id| (id, 20)),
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

    if alice_ext_id.is_some() {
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
    }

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
