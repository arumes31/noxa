use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use noxa_framecrypt::{Encryptor, canonical_h264};
use noxa_gocompat_time::Time;
use noxa_nativesender::{
    AUDIO_TRACK_ID, Config, PEER_NATIVE, PeerConnectionState, RtcpFeedbackPacket, Sender, TRACK_ID,
    TrackSlot, next_audio_timestamp,
};
use noxa_nativesender_sendertest::{Receiver, decrypt, decrypt_opus};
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
fn sender_streams_encrypted_frames_to_receiver() {
    let server = Arc::new(Receiver::new(0x1020_3040, 0x5060_7080));
    let mut material = [0u8; 32];
    getrandom::fill(&mut material).expect("random");
    let keys = Arc::new(Mutex::new(Encryptor::new()));
    let keyframe_requests = Arc::new(AtomicUsize::new(0));
    let kfr_clone = Arc::clone(&keyframe_requests);
    let start = Time::from_unix(1_700_000_000, 0);

    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(server.clone()),
            transport: Some(server.clone()),
            keys: Some(Arc::clone(&keys)),
            audio_keys: None,
            on_keyframe_request: Some(Arc::new(move || {
                kfr_clone.fetch_add(1, Ordering::SeqCst);
            })),
            on_estimate: None,
            initial_bitrate: 0,
            max_bitrate: 0,
            start_time: Some(start),
        })
        .expect("new sender"),
    );
    server.set_sender(Arc::clone(&sender));

    let offer = server.offer0().expect("offer");
    assert_eq!(offer.peer, PEER_NATIVE);
    assert_eq!(offer.media_e2ee, MEDIA_E2EE_VERSION);
    assert_eq!(
        offer.tracks,
        vec![TrackSlot {
            track_id: TRACK_ID.to_owned(),
            slot: "screen".to_owned(),
        }]
    );
    assert_eq!(sender.connection_state(), PeerConnectionState::Connected);

    // Leading delta frame dropped in key gap (not ErrNoKey).
    let err = sender
        .write_frame(&encoder_au(false, &[7]), false, &[], start)
        .unwrap_err();
    assert!(err.is_dropped() && !err.is_no_key(), "got {err}");

    // Fail closed: keyless keyframe returns ErrDropped wrapping ErrNoKey.
    let err = sender
        .write_frame(&encoder_au(true, &[1, 2, 3]), true, &[], start)
        .unwrap_err();
    assert!(err.is_dropped() && err.is_no_key(), "got {err}");

    {
        let mut enc = keys.lock().unwrap();
        enc.set_key(1, 3, &material).expect("set key");
        enc.activate(1).expect("activate");
    }

    // After key gap a delta frame is still withheld until a keyframe.
    let err = sender
        .write_frame(&encoder_au(false, &[9]), false, &[], start.add(1_000_000))
        .unwrap_err();
    assert!(err.is_dropped(), "got {err}");

    let mut want = Vec::new();
    for i in 0..30usize {
        let key = i % 10 == 0;
        let mut payload = vec![0u8; 100 + i * 300];
        getrandom::fill(&mut payload).expect("random");
        for b in &mut payload {
            *b |= 1; // avoid accidental Annex-B start codes
        }
        let au = encoder_au(key, &payload);
        let (canonical, _) = canonical_h264(&au, &[], &[]).expect("canonical");
        want.push(canonical);
        sender
            .write_frame(&au, key, &[], start.add(((i + 2) as i64) * 16_000_000))
            .unwrap_or_else(|e| panic!("frame {i}: {e}"));
    }

    let ssrc = server.observed_ssrc().expect("ssrc");
    assert_eq!(ssrc, sender.stats().ssrc);

    for (i, expected) in want.iter().enumerate() {
        let frame = server
            .next_frame()
            .unwrap_or_else(|| panic!("frame {i} missing"));
        let got = decrypt(&material, &frame).unwrap_or_else(|e| panic!("decrypt {i}: {e}"));
        assert_eq!(&got, expected, "frame {i} mismatch");
        assert_eq!(*frame.last().unwrap(), 3, "frame {i} key index");
    }

    // PLI from SFU reaches encoder callback.
    let before = keyframe_requests.load(Ordering::SeqCst);
    server.write_rtcp(&[RtcpFeedbackPacket::PictureLossIndication { media_ssrc: ssrc }]);
    assert!(keyframe_requests.load(Ordering::SeqCst) > before);

    let st = sender.stats();
    assert_eq!(st.frames_sent, 30);
    assert_eq!(st.keyframes_sent, 3);
    assert_eq!(st.frames_dropped, 3);
    assert!(st.packets_sent >= 30);
    assert!(st.bytes_sent > 0);
    sender.close().expect("close");
    assert_eq!(sender.connection_state(), PeerConnectionState::Closed);
}

#[test]
fn next_audio_timestamp_cases() {
    let cases = [
        (false, 0u32, 5000u32, 5000u32),
        (true, 5000, 5960, 5960),
        (true, 5000, 6200, 5960),
        (true, 5000, 5100, 5960),
        (true, 5000, 48000, 48000),
        (true, 0xffff_ff00, 0x0000_03c0, 0x0000_02c0),
    ];
    for (sent, last, anchor, want) in cases {
        assert_eq!(
            next_audio_timestamp(sent, last, anchor),
            want,
            "next_audio_timestamp({sent}, {last}, {anchor})"
        );
    }
}

#[test]
fn sender_streams_encrypted_audio() {
    let server = Arc::new(Receiver::new(0x1111_2222, 0x3333_4444));
    let video = Arc::new(Mutex::new(Encryptor::new()));
    let audio = Arc::new(Mutex::new(Encryptor::new()));
    let material = [5u8; 32];
    let start = Time::from_unix(1_700_000_000, 0);

    let sender = Arc::new(
        Sender::new(Config {
            signaling: Some(server.clone()),
            transport: Some(server.clone()),
            keys: Some(video),
            audio_keys: Some(Arc::clone(&audio)),
            on_keyframe_request: None,
            on_estimate: None,
            initial_bitrate: 0,
            max_bitrate: 0,
            start_time: Some(start),
        })
        .expect("new sender"),
    );
    server.set_sender(Arc::clone(&sender));

    let offer = server.offer0().expect("offer");
    assert_eq!(offer.tracks.len(), 2);
    assert_eq!(
        offer.tracks[1],
        TrackSlot {
            track_id: AUDIO_TRACK_ID.to_owned(),
            slot: "screenaudio".to_owned(),
        }
    );

    // Keyless audio is dropped (fail closed).
    let err = sender.write_audio(&[0xfc, 1, 2], start).unwrap_err();
    assert!(err.is_dropped() && err.is_no_key());

    {
        let mut enc = audio.lock().unwrap();
        enc.set_key(1, 4, &material).expect("set key");
        enc.activate(1).expect("activate");
    }

    for i in 0..20usize {
        let mut packet = vec![0xfc, i as u8];
        packet.extend(std::iter::repeat_n(i as u8, 100));
        sender
            .write_audio(&packet, start.add((i as i64) * 20_000_000))
            .unwrap_or_else(|e| panic!("audio {i}: {e}"));
    }

    let mut first_ts = 0u32;
    for i in 0..20usize {
        let p = server
            .next_audio()
            .unwrap_or_else(|| panic!("audio {i} missing"));
        assert_eq!(p.header.ssrc, sender.stats().audio_ssrc);
        if i == 0 {
            first_ts = p.header.timestamp;
            assert!(p.header.marker);
        } else {
            assert!(!p.header.marker);
            assert_eq!(p.header.timestamp, first_ts + (i as u32) * 960);
        }
        let got = decrypt_opus(&material, &p.payload).expect("decrypt opus");
        assert_eq!(got[1], i as u8);
        assert_eq!(got.len(), 102);
    }

    let st = sender.stats();
    assert_eq!(st.audio_frames_sent, 20);
    assert_eq!(st.audio_frames_dropped, 1);
}
