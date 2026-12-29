use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_framecrypt::{Encryptor, canonical_h264};
use noxa_gocompat_time::Time;
use noxa_nativesender::{
    Config, H264Payloader, IceCandidate, PEER_NATIVE, PeerConnectionState, RtcPeerTransport,
    RtcTransportConfig, Sender, Signaling,
};
use noxa_nativesender_sendertest::{
    Error, H264Depacketizer, Receiver, RtcLoopbackReceiver, decrypt, decrypt_opus,
};

#[test]
fn decrypt_rejects_missing_slice_and_bad_key() {
    let material = [0x42u8; 32];
    let wrong = [0x99u8; 32];

    assert_eq!(
        decrypt(&material, &[0, 0, 0, 1, 0x67, 1, 2, 3]),
        Err(Error::NoSliceNal)
    );
    assert_eq!(
        decrypt_opus(&material, &[0xfc, 1, 2]),
        Err(Error::NoEncryptedTrailer)
    );

    let mut enc = Encryptor::new();
    enc.set_key(1, 2, &material).unwrap();
    enc.activate(1).unwrap();

    let canonical = [0, 0, 0, 1, 0x41, 0x9a, 1, 2, 3, 4, 5, 6];
    let sealed = enc.encrypt_h264(&canonical, 7, 90_000).unwrap();
    assert_eq!(decrypt(&material, &sealed).unwrap(), canonical);
    assert_eq!(decrypt(&wrong, &sealed), Err(Error::AuthenticationFailed));

    let opus = [0xfc, 10, 20, 30, 40];
    let sealed_opus = enc.encrypt_opus(&opus, 8, 48_000).unwrap();
    assert_eq!(decrypt_opus(&material, &sealed_opus).unwrap(), opus);
    assert_eq!(
        decrypt_opus(&wrong, &sealed_opus),
        Err(Error::AuthenticationFailed)
    );
}

#[test]
fn payloader_depacketizer_roundtrip_stap_a_and_fua() {
    let sps = [0x67, 0x42, 0xc0, 0x1f];
    let pps = [0x68, 0x87, 0xcb, 0x83];
    let mut idr = vec![0x65, 0x88];
    idr.extend((0u16..2500).map(|i| ((i % 251) + 1) as u8));

    let mut au = Vec::new();
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&sps);
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&pps);
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&idr);

    let mut payloader = H264Payloader::default();
    let rtp_payloads = payloader.payload(1200, &au);
    assert!(rtp_payloads.len() >= 4); // STAP-A + >=3 FU-A fragments

    let mut depkt = H264Depacketizer::default();
    let mut rebuilt = Vec::new();
    for p in &rtp_payloads {
        rebuilt.extend_from_slice(&depkt.unmarshal(p).unwrap());
    }
    assert_eq!(rebuilt, au);
}

#[test]
fn receiver_rejects_non_native_candidate_and_tracks_candidate_before_offer() {
    let recv = Receiver::default();
    let err = recv
        .candidate(IceCandidate {
            candidate: "cand1".to_owned(),
            sdp_mid: "0".to_owned(),
            sdp_mline_index: 0,
            peer: String::new(),
        })
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("candidate without native peer tag")
    );

    recv.candidate(IceCandidate {
        candidate: "early".to_owned(),
        sdp_mid: "0".to_owned(),
        sdp_mline_index: 0,
        peer: PEER_NATIVE.to_owned(),
    })
    .unwrap();
    assert_eq!(recv.candidates_before_offer(), vec!["early".to_owned()]);
}

#[test]
fn rtc_loopback_receiver_decrypts_live_srtp_h264_and_opus() {
    let receiver = Arc::new(RtcLoopbackReceiver::new().expect("rtc loopback receiver"));
    let transport = Arc::new(
        RtcPeerTransport::new(RtcTransportConfig::loopback(true)).expect("rtc peer transport"),
    );

    let video_keys = Arc::new(Mutex::new(Encryptor::new()));
    let audio_keys = Arc::new(Mutex::new(Encryptor::new()));
    let mut video_mat = [0u8; 32];
    let mut audio_mat = [0u8; 32];
    getrandom::fill(&mut video_mat).expect("video key");
    getrandom::fill(&mut audio_mat).expect("audio key");
    {
        let mut enc = video_keys.lock().unwrap();
        enc.set_key(1, 2, &video_mat).unwrap();
        enc.activate(1).unwrap();
    }
    {
        let mut enc = audio_keys.lock().unwrap();
        enc.set_key(1, 3, &audio_mat).unwrap();
        enc.activate(1).unwrap();
    }

    let start = Time::from_unix(1_700_000_000, 0);
    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(Arc::clone(&receiver) as Arc<dyn Signaling>),
            transport: Some(transport),
            keys: Some(video_keys),
            audio_keys: Some(audio_keys),
            on_keyframe_request: None,
            on_estimate: None,
            initial_bitrate: 0,
            max_bitrate: 0,
            start_time: Some(start),
        })
        .expect("new sender"),
    );
    receiver.set_sender(&sender);

    assert!(
        receiver.wait_connected(Duration::from_secs(10)),
        "loopback receiver did not connect"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while sender.connection_state() != PeerConnectionState::Connected {
        assert!(Instant::now() < deadline, "sender did not connect");
        std::thread::sleep(Duration::from_millis(10));
    }

    let sps = [0x67u8, 0x42, 0xc0, 0x1f];
    let pps = [0x68u8, 0x87, 0xcb, 0x83];
    let mut idr = vec![0x65u8, 0x88];
    idr.extend((0u16..1800).map(|i| ((i % 251) + 1) as u8));
    let mut au = Vec::new();
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&sps);
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&pps);
    au.extend_from_slice(&[0, 0, 0, 1]);
    au.extend_from_slice(&idr);
    let (want_video, _) = canonical_h264(&au, &[], &[]).unwrap();

    sender
        .write_frame(&au, true, &[], start)
        .expect("write h264");
    let opus_plain = [0xfc, 42, 43, 44, 45, 46, 47];
    sender.write_audio(&opus_plain, start).expect("write opus");

    let rx_video = receiver
        .recv_frame_timeout(Duration::from_secs(5))
        .expect("received encrypted h264");
    assert_eq!(
        decrypt(&video_mat, &rx_video).expect("decrypt h264"),
        want_video
    );

    let rx_audio = receiver
        .recv_audio_timeout(Duration::from_secs(5))
        .expect("received encrypted opus");
    assert_eq!(
        decrypt_opus(&audio_mat, &rx_audio.payload).expect("decrypt opus"),
        opus_plain
    );
    assert!(receiver.candidates_before_offer().is_empty());
    assert!(receiver.depacketize_errors().is_empty());

    sender.close().expect("close sender");
    receiver.close();
}

#[test]
fn rtc_loopback_receiver_buffers_candidate_before_offer_and_strips_a_prefix() {
    let receiver = Arc::new(RtcLoopbackReceiver::new().expect("rtc loopback receiver"));

    // Deliver a remote ICE candidate (with leading "a=" prefix) BEFORE offer().
    receiver
        .candidate(IceCandidate {
            candidate: "a=candidate:99 1 udp 2122260223 127.0.0.1 12345 typ host".to_owned(),
            sdp_mid: "0".to_owned(),
            sdp_mline_index: 0,
            peer: PEER_NATIVE.to_owned(),
        })
        .expect("candidate before offer must be buffered cleanly");
    assert_eq!(receiver.candidates_before_offer().len(), 1);

    // Now negotiate a live Sender through the same receiver; buffered candidate
    // is drained right after set_remote_description and the session connects.
    let transport = Arc::new(
        RtcPeerTransport::new(RtcTransportConfig::loopback(false)).expect("rtc peer transport"),
    );
    let video_keys = Arc::new(Mutex::new(Encryptor::new()));
    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(Arc::clone(&receiver) as Arc<dyn Signaling>),
            transport: Some(transport),
            keys: Some(video_keys),
            audio_keys: None,
            on_keyframe_request: None,
            on_estimate: None,
            initial_bitrate: 0,
            max_bitrate: 0,
            start_time: None,
        })
        .expect("new sender after pre-offer candidate"),
    );
    receiver.set_sender(&sender);

    assert!(
        receiver.wait_connected(Duration::from_secs(10)),
        "receiver did not connect after draining buffered pre-offer candidate"
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while sender.connection_state() != PeerConnectionState::Connected {
        assert!(Instant::now() < deadline, "sender did not connect");
        std::thread::sleep(Duration::from_millis(10));
    }

    sender.close().expect("close sender");
    receiver.close();
}
