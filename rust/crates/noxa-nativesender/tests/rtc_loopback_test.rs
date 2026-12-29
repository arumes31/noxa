use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use noxa_framecrypt::{Encryptor, canonical_h264};
use noxa_gocompat_time::Time;
use noxa_nativesender::{
    AUDIO_TRACK_ID, Config, Error, IceTransportPolicy, Ladder, Level, PEER_NATIVE,
    PeerConnectionState, RtcPeerTransport, RtcTransportConfig, Sender, TRACK_ID, TrackSlot,
};
use noxa_nativesender_sendertest::{RtcLoopbackReceiver, decrypt, decrypt_opus};
use noxa_netproto::MEDIA_E2EE_VERSION;

const TEST_SPS: &[u8] = &[
    0x67, 0x42, 0xc0, 0x1f, 0x0f, 0xd9, 0x1f, 0x88, 0x88, 0x84, 0, 0, 3, 0, 4, 0, 0, 3, 0, 0xc8,
    0x3c, 0x60, 0xc9, 0x20,
];
const TEST_PPS: &[u8] = &[0x68, 0x87, 0xcb, 0x83, 0xcb, 0x20];

fn encoder_au(key: bool, payload: &[u8]) -> Vec<u8> {
    let mut au = vec![0, 0, 0, 1, 0x09, 0x10, 0, 0, 1, 0x06, 0x05, 0x01, 0x80];
    let slice: &[u8] = if key {
        au.extend_from_slice(&[0, 0, 0, 1]);
        au.extend_from_slice(TEST_SPS);
        au.extend_from_slice(&[0, 0, 1]);
        au.extend_from_slice(TEST_PPS);
        &[0x65, 0x88]
    } else {
        &[0x41, 0x9a]
    };
    au.extend_from_slice(&[0, 0, 1]);
    au.extend_from_slice(slice);
    au.extend_from_slice(payload);
    au
}

#[test]
fn rtc_sender_streams_encrypted_h264_and_handles_pli_fir_and_gcc_ladder() {
    let receiver = Arc::new(RtcLoopbackReceiver::new().expect("loopback receiver"));
    let transport = Arc::new(
        RtcPeerTransport::new(RtcTransportConfig::loopback(false)).expect("rtc peer transport"),
    );

    let mut material = [0u8; 32];
    getrandom::fill(&mut material).expect("random");
    let keys = Arc::new(Mutex::new(Encryptor::new()));
    let keyframe_requests = Arc::new(AtomicUsize::new(0));
    let kfr_cb = Arc::clone(&keyframe_requests);

    let top = Level {
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate: 8_000_000,
    };
    let ladder = Arc::new(Mutex::new(Ladder::new(top, 6_000_000)));
    let ladder_cb = Arc::clone(&ladder);
    let estimate_updates = Arc::new(AtomicUsize::new(0));
    let est_cb = Arc::clone(&estimate_updates);
    let start = Time::from_unix(1_700_000_000, 0);

    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(Arc::clone(&receiver) as Arc<dyn noxa_nativesender::Signaling>),
            transport: Some(Arc::clone(&transport) as Arc<dyn noxa_nativesender::PeerTransport>),
            keys: Some(Arc::clone(&keys)),
            audio_keys: None,
            on_keyframe_request: Some(Arc::new(move || {
                kfr_cb.fetch_add(1, Ordering::SeqCst);
            })),
            on_estimate: Some(Arc::new(move |bps| {
                est_cb.fetch_add(1, Ordering::SeqCst);
                let mut l = ladder_cb.lock().unwrap();
                l.update(bps, start.add(1_000_000_000));
            })),
            initial_bitrate: 6_000_000,
            max_bitrate: 8_000_000,
            start_time: Some(start),
        })
        .expect("new sender"),
    );

    let saw_connected_cb = Arc::new(AtomicBool::new(false));
    let saw_cb = Arc::clone(&saw_connected_cb);
    sender.on_connection_state_change(Arc::new(move |state| {
        if state == PeerConnectionState::Connected {
            saw_cb.store(true, Ordering::SeqCst);
        }
    }));
    receiver.set_sender(&sender);

    let offer = receiver.offer0().expect("offer");
    assert_eq!(offer.peer, PEER_NATIVE);
    assert_eq!(offer.media_e2ee, MEDIA_E2EE_VERSION);
    assert_eq!(
        offer.tracks,
        vec![TrackSlot {
            track_id: TRACK_ID.to_owned(),
            slot: "screen".to_owned(),
        }]
    );
    assert!(
        receiver.candidates_before_offer().is_empty(),
        "local candidates must be staged until answer"
    );

    // Verify Sender::Config initial_bitrate (6 Mbps) was wired into RtcPeerTransport.
    assert_eq!(
        sender.stats().estimate_bps,
        6_000_000,
        "Sender::Config initial_bitrate must be wired into SendSideBwe"
    );

    // Wait for real ICE + DTLS + SRTP handshake to finish on both peers.
    assert!(
        receiver.wait_connected(Duration::from_secs(10)),
        "receiver did not reach Connected"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while sender.connection_state() != PeerConnectionState::Connected
        || !saw_connected_cb.load(Ordering::SeqCst)
    {
        assert!(Instant::now() < deadline, "sender did not reach Connected");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        saw_connected_cb.load(Ordering::SeqCst),
        "on_connection_state_change callback did not observe Connected"
    );

    // Key gap & fail-closed checks.
    let err = sender
        .write_frame(&encoder_au(false, &[7]), false, &[], start)
        .unwrap_err();
    assert!(err.is_dropped() && !err.is_no_key(), "got {err}");

    let err = sender
        .write_frame(&encoder_au(true, &[1, 2, 3]), true, &[], start)
        .unwrap_err();
    assert!(err.is_dropped() && err.is_no_key(), "got {err}");

    {
        let mut enc = keys.lock().unwrap();
        enc.set_key(1, 3, &material).expect("set key");
        enc.activate(1).expect("activate");
    }

    let err = sender
        .write_frame(&encoder_au(false, &[9]), false, &[], start.add(1_000_000))
        .unwrap_err();
    assert!(err.is_dropped(), "got {err}");

    // Stream 30 real LiveKit-encrypted H.264 frames across FU-A boundaries over live SRTP.
    let mut want = Vec::new();
    for i in 0..30usize {
        let key = i % 10 == 0;
        let mut payload = vec![0u8; 100 + i * 300];
        getrandom::fill(&mut payload).expect("random");
        for b in &mut payload {
            *b |= 1;
        }
        let au = encoder_au(key, &payload);
        let (canonical, _) = canonical_h264(&au, &[], &[]).expect("canonical");
        want.push(canonical);
        sender
            .write_frame(&au, key, &[], start.add(((i + 2) as i64) * 16_000_000))
            .unwrap_or_else(|e| panic!("frame {i}: {e}"));
    }

    let ssrc = receiver
        .wait_ssrc(Duration::from_secs(5))
        .expect("receiver did not observe video SSRC");
    assert_eq!(ssrc, sender.stats().ssrc);

    for (i, expected) in want.iter().enumerate() {
        let frame = receiver
            .recv_frame_timeout(Duration::from_secs(5))
            .unwrap_or_else(|| panic!("frame {i} not received over live SRTP"));
        let got = decrypt(&material, &frame).unwrap_or_else(|e| panic!("decrypt {i}: {e}"));
        assert_eq!(&got, expected, "frame {i} mismatch after SRTP+E2EE");
        assert_eq!(*frame.last().unwrap(), 3, "frame {i} key index");
    }
    assert!(receiver.depacketize_errors().is_empty());

    // Real encrypted SRTCP PLI triggers on_keyframe_request.
    let before_pli = keyframe_requests.load(Ordering::SeqCst);
    receiver.write_rtcp_pli(ssrc).expect("write PLI");
    let deadline = Instant::now() + Duration::from_secs(5);
    while keyframe_requests.load(Ordering::SeqCst) <= before_pli {
        assert!(
            Instant::now() < deadline,
            "PLI did not trigger keyframe request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Real encrypted SRTCP FIR also triggers on_keyframe_request.
    let before_fir = keyframe_requests.load(Ordering::SeqCst);
    receiver.write_rtcp_fir(ssrc, 1).expect("write FIR");
    let deadline = Instant::now() + Duration::from_secs(5);
    while keyframe_requests.load(Ordering::SeqCst) <= before_fir {
        assert!(
            Instant::now() < deadline,
            "FIR did not trigger keyframe request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // Real encrypted SRTCP REMB lowers effective bitrate estimate and steps Ladder down.
    receiver
        .write_rtcp_remb(ssrc, 1_200_000.0)
        .expect("write REMB");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let cur_est = sender.stats().estimate_bps;
        let cur_level = ladder.lock().unwrap().current();
        if cur_est == 1_200_000 && cur_level.fps == 30 && cur_level.max_height == 720 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "REMB did not lower effective bitrate and step down ladder (estimate_bps={cur_est}, level={cur_level:?})"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(estimate_updates.load(Ordering::SeqCst) > 0);
    let level = ladder.lock().unwrap().current();
    assert_eq!(level.fps, 30, "expected ladder step-down to 30 fps");
    assert_eq!(level.max_height, 720, "expected ladder step-down to 720p");

    let st = sender.stats();
    assert_eq!(st.frames_sent, 30);
    assert_eq!(st.keyframes_sent, 3);
    assert_eq!(st.frames_dropped, 3);
    assert!(st.packets_sent >= 30);
    assert!(st.bytes_sent > 0);
    assert_eq!(st.estimate_bps, 1_200_000);

    sender.close().expect("close sender");
    assert_eq!(sender.connection_state(), PeerConnectionState::Closed);
    assert_eq!(
        sender
            .write_frame(&encoder_au(true, &[1]), true, &[], start)
            .unwrap_err(),
        Error::Closed
    );

    let weak = Arc::downgrade(&sender);
    drop(sender);
    assert!(weak.upgrade().is_none(), "Sender leaked in Arc cycle");
    receiver.close();
}

#[test]
fn rtc_sender_streams_encrypted_h264_and_opus_audio_loopback() {
    let receiver = Arc::new(RtcLoopbackReceiver::new().expect("loopback receiver"));
    let transport = Arc::new(
        RtcPeerTransport::new(RtcTransportConfig::loopback(true)).expect("rtc peer transport"),
    );

    let video_keys = Arc::new(Mutex::new(Encryptor::new()));
    let audio_keys = Arc::new(Mutex::new(Encryptor::new()));
    let video_mat = [0x11u8; 32];
    let audio_mat = [0x55u8; 32];
    let start = Time::from_unix(1_700_000_000, 0);

    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(Arc::clone(&receiver) as Arc<dyn noxa_nativesender::Signaling>),
            transport: Some(Arc::clone(&transport) as Arc<dyn noxa_nativesender::PeerTransport>),
            keys: Some(Arc::clone(&video_keys)),
            audio_keys: Some(Arc::clone(&audio_keys)),
            on_keyframe_request: None,
            on_estimate: None,
            initial_bitrate: 0,
            max_bitrate: 0,
            start_time: Some(start),
        })
        .expect("new sender with audio"),
    );
    receiver.set_sender(&sender);

    let offer = receiver.offer0().expect("offer");
    assert_eq!(offer.tracks.len(), 2);
    assert_eq!(
        offer.tracks[1],
        TrackSlot {
            track_id: AUDIO_TRACK_ID.to_owned(),
            slot: "screenaudio".to_owned(),
        }
    );

    assert!(receiver.wait_connected(Duration::from_secs(10)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while sender.connection_state() != PeerConnectionState::Connected {
        assert!(Instant::now() < deadline, "sender did not connect");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Keyless audio fails closed.
    let err = sender.write_audio(&[0xfc, 1, 2], start).unwrap_err();
    assert!(err.is_dropped() && err.is_no_key());

    {
        let mut enc = video_keys.lock().unwrap();
        enc.set_key(1, 2, &video_mat).expect("video set key");
        enc.activate(1).expect("video activate");
    }
    {
        let mut enc = audio_keys.lock().unwrap();
        enc.set_key(1, 4, &audio_mat).expect("audio set key");
        enc.activate(1).expect("audio activate");
    }

    // Send 5 video frames + 20 Opus audio frames over the same live SRTP session.
    let mut want_video = Vec::new();
    for i in 0..5usize {
        let key = i == 0;
        let payload = vec![(i as u8) | 1; 200];
        let au = encoder_au(key, &payload);
        let (canonical, _) = canonical_h264(&au, &[], &[]).expect("canonical");
        want_video.push(canonical);
        sender
            .write_frame(&au, key, &[], start.add((i as i64) * 33_000_000))
            .expect("write video");
    }

    for i in 0..20usize {
        let mut packet = vec![0xfc, i as u8];
        packet.extend(std::iter::repeat_n(i as u8, 100));
        sender
            .write_audio(&packet, start.add((i as i64) * 20_000_000))
            .expect("write audio");
    }

    for (i, expected) in want_video.iter().enumerate() {
        let frame = receiver
            .recv_frame_timeout(Duration::from_secs(5))
            .unwrap_or_else(|| panic!("video frame {i} missing"));
        let plain = decrypt(&video_mat, &frame).expect("decrypt video");
        assert_eq!(&plain, expected);
    }

    let mut first_ts = 0u32;
    for i in 0..20usize {
        let p = receiver
            .recv_audio_timeout(Duration::from_secs(5))
            .unwrap_or_else(|| panic!("audio packet {i} missing"));
        assert_eq!(p.header.ssrc, sender.stats().audio_ssrc);
        if i == 0 {
            first_ts = p.header.timestamp;
            assert!(p.header.marker);
        } else {
            assert!(!p.header.marker);
            assert_eq!(p.header.timestamp, first_ts + (i as u32) * 960);
        }
        let got = decrypt_opus(&audio_mat, &p.payload).expect("decrypt opus");
        assert_eq!(got[1], i as u8);
        assert_eq!(got.len(), 102);
    }

    let st = sender.stats();
    assert_eq!(st.frames_sent, 5);
    assert_eq!(st.audio_frames_sent, 20);
    assert_eq!(st.audio_frames_dropped, 1);

    sender.close().expect("close");
    receiver.close();
}

#[test]
fn rtc_transport_relay_policy_fails_closed_without_host_leak() {
    let err = match RtcPeerTransport::new(RtcTransportConfig {
        ice_transport_policy: IceTransportPolicy::Relay,
        include_loopback: true,
        ..RtcTransportConfig::default()
    }) {
        Ok(_) => panic!("Relay policy must fail closed"),
        Err(e) => e,
    };
    assert!(
        matches!(err, Error::Transport(ref msg) if msg.contains("Relay") && msg.contains("host candidates")),
        "unexpected error: {err}"
    );
}

#[test]
fn rtc_on_estimate_calling_sender_stats_does_not_deadlock() {
    let receiver = Arc::new(RtcLoopbackReceiver::new().expect("loopback receiver"));
    let transport = Arc::new(
        RtcPeerTransport::new(RtcTransportConfig::loopback(false)).expect("rtc peer transport"),
    );

    let material = [0x33u8; 32];
    let keys = Arc::new(Mutex::new(Encryptor::new()));
    {
        let mut enc = keys.lock().unwrap();
        enc.set_key(1, 2, &material).expect("set key");
        enc.activate(1).expect("activate");
    }

    let sender_ref: Arc<OnceLock<Weak<Sender>>> = Arc::new(OnceLock::new());
    let sender_ref_cb = Arc::clone(&sender_ref);
    let observed_stats_bps = Arc::new(AtomicI64::new(0));
    let obs_cb = Arc::clone(&observed_stats_bps);
    let start = Time::from_unix(1_700_000_000, 0);

    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(Arc::clone(&receiver) as Arc<dyn noxa_nativesender::Signaling>),
            transport: Some(Arc::clone(&transport) as Arc<dyn noxa_nativesender::PeerTransport>),
            keys: Some(keys),
            audio_keys: None,
            on_keyframe_request: None,
            on_estimate: Some(Arc::new(move |bps| {
                // Re-entrantly calling sender.stats() inside on_estimate must
                // NEVER deadlock on TransportInner::state.
                if let Some(weak) = sender_ref_cb.get()
                    && let Some(s) = weak.upgrade()
                {
                    let st = s.stats();
                    if st.estimate_bps == 1_000_000 {
                        obs_cb.store(bps, Ordering::SeqCst);
                    }
                }
            })),
            initial_bitrate: 4_000_000,
            max_bitrate: 8_000_000,
            start_time: Some(start),
        })
        .expect("new sender"),
    );
    let _ = sender_ref.set(Arc::downgrade(&sender));
    receiver.set_sender(&sender);

    assert!(receiver.wait_connected(Duration::from_secs(10)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while sender.connection_state() != PeerConnectionState::Connected {
        assert!(Instant::now() < deadline, "sender did not connect");
        std::thread::sleep(Duration::from_millis(10));
    }

    let au = encoder_au(true, &[0x11; 200]);
    sender.write_frame(&au, true, &[], start).expect("frame");
    let ssrc = receiver.wait_ssrc(Duration::from_secs(5)).expect("ssrc");

    receiver
        .write_rtcp_remb(ssrc, 1_000_000.0)
        .expect("write REMB");
    let deadline = Instant::now() + Duration::from_secs(5);
    while observed_stats_bps.load(Ordering::SeqCst) != 1_000_000 {
        assert!(
            Instant::now() < deadline,
            "on_estimate callback calling sender.stats() timed out or deadlocked"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    sender.close().expect("close");
    receiver.close();
}

#[test]
fn rtc_live_twcc_and_rtcp_sr_rr_feedback() {
    let receiver = Arc::new(RtcLoopbackReceiver::new().expect("loopback receiver"));
    let transport = Arc::new(
        RtcPeerTransport::new(RtcTransportConfig::loopback(false)).expect("rtc peer transport"),
    );

    let material = [0x44u8; 32];
    let keys = Arc::new(Mutex::new(Encryptor::new()));
    {
        let mut enc = keys.lock().unwrap();
        enc.set_key(1, 2, &material).expect("set key");
        enc.activate(1).expect("activate");
    }

    let start = Time::from_unix(1_700_000_000, 0);
    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(Arc::clone(&receiver) as Arc<dyn noxa_nativesender::Signaling>),
            transport: Some(Arc::clone(&transport) as Arc<dyn noxa_nativesender::PeerTransport>),
            keys: Some(keys),
            audio_keys: None,
            on_keyframe_request: None,
            on_estimate: None,
            initial_bitrate: 3_000_000,
            max_bitrate: 8_000_000,
            start_time: Some(start),
        })
        .expect("new sender"),
    );
    receiver.set_sender(&sender);

    assert!(receiver.wait_connected(Duration::from_secs(10)));
    let deadline = Instant::now() + Duration::from_secs(10);
    while sender.connection_state() != PeerConnectionState::Connected {
        assert!(Instant::now() < deadline, "sender did not connect");
        std::thread::sleep(Duration::from_millis(10));
    }

    // Stream paced video frames across >1s so rtc's 1s SR/RR interceptors and
    // TWCC receiver feedback both fire over live UDP/SRTP/SRTCP.
    let stream_deadline = Instant::now() + Duration::from_secs(4);
    let mut frame_idx = 0i64;
    while !sender.stats().has_remote && Instant::now() < stream_deadline {
        let is_key = frame_idx % 15 == 0;
        let au = encoder_au(is_key, &[0x21; 1400]);
        sender
            .write_frame(&au, is_key, &[], start.add(frame_idx * 50_000_000))
            .expect("write frame");
        frame_idx += 1;
        std::thread::sleep(Duration::from_millis(50));
    }

    let st = sender.stats();
    assert!(
        st.has_remote,
        "expected live RTCP ReceiverReport from RtcLoopbackReceiver (frames_sent={})",
        st.frames_sent
    );
    assert!(st.estimate_bps > 0);
    assert!(st.packets_sent >= st.frames_sent);

    sender.close().expect("close");
    receiver.close();
}
