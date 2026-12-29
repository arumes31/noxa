use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use noxa_connectionbenchmark::{
    MediaPeer, Options, PeerEvent, Progress, RtcMediaPeer, RtcMediaPeerConfig, RtcMediaPeerFactory,
    SyntheticRtpPacket, read_frame_async, run_with_peer, write_frame_async,
};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, MSG_CHANNEL_JOINED,
    MSG_ICE_CANDIDATE, MSG_JOIN_CHANNEL, MSG_SERVER_INFO_QUERY, MSG_SERVER_INFO_RESPONSE,
    MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MessageType,
};
use noxa_webrtc::{
    Engine, MEDIA_OPUS_PAYLOAD_TYPE, MIME_TYPE_OPUS, NetworkConfig, RemoteTrack, RtpCodecCapability,
};
use rustls::ServerConfig;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_rustls::TlsAcceptor;

#[tokio::test]
async fn live_two_rtc_media_peers_loopback_handshake_and_rtp() {
    let (ev_a_tx, mut ev_a_rx) = mpsc::unbounded_channel();
    let (ev_b_tx, mut ev_b_rx) = mpsc::unbounded_channel();

    let peer_a = RtcMediaPeer::new(Vec::new(), ev_a_tx, RtcMediaPeerConfig::loopback())
        .expect("create peer_a");
    let peer_b = RtcMediaPeer::new(Vec::new(), ev_b_tx, RtcMediaPeerConfig::loopback())
        .expect("create peer_b");

    let offer = peer_a.create_offer().await.expect("peer_a create_offer");
    assert!(
        offer.contains("a=candidate:"),
        "offer should include host candidate"
    );
    let answer = peer_b
        .handle_remote_offer(offer)
        .await
        .expect("peer_b handle_remote_offer");
    peer_a
        .set_remote_answer(answer)
        .await
        .expect("peer_a set_remote_answer");

    // Verify each loopback peer emits its host candidate exactly once (no duplicates)
    // and that trickle ICE admission (including optional leading "a=" prefix) succeeds.
    let cands_a = peer_a.local_candidates();
    let cands_b = peer_b.local_candidates();
    assert_eq!(
        cands_a.len(),
        1,
        "expected 1 unique local candidate on peer_a"
    );
    assert_eq!(
        cands_b.len(),
        1,
        "expected 1 unique local candidate on peer_b"
    );
    for c in cands_a {
        peer_b
            .add_ice_candidate(format!("a={}", c.candidate), c.sdp_mid, c.sdp_mline_index)
            .await
            .expect("peer_b add_ice_candidate");
    }
    for c in cands_b {
        peer_a
            .add_ice_candidate(c.candidate, c.sdp_mid, c.sdp_mline_index)
            .await
            .expect("peer_a add_ice_candidate");
    }

    // Wait for both peers to connect over real ICE + DTLS + SRTP.
    let wait_connected = async |rx: &mut mpsc::UnboundedReceiver<PeerEvent>| {
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = rx.recv().await {
                if matches!(ev, PeerEvent::Connected) {
                    return;
                }
            }
            panic!("event channel closed before Connected");
        })
        .await
        .expect("timed out waiting for Connected");
    };
    tokio::join!(wait_connected(&mut ev_a_rx), wait_connected(&mut ev_b_rx));

    // Send synthetic Opus RTP packets from A -> B and verify delivery on B.
    for seq in 1u16..=8 {
        peer_a
            .write_rtp(SyntheticRtpPacket {
                sequence_number: seq,
                timestamp: u32::from(seq) * 960,
                payload: vec![0xf8, 0xff, 0xfe],
            })
            .await
            .expect("peer_a write_rtp");
    }

    let mut received_seqs = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(5), async {
        while received_seqs.len() < 8 {
            match ev_b_rx.recv().await {
                Some(PeerEvent::Rtp {
                    sequence_number,
                    timestamp,
                }) => {
                    assert_eq!(timestamp, u32::from(sequence_number) * 960);
                    received_seqs.push(sequence_number);
                }
                Some(PeerEvent::RemoteTrack { is_audio, .. }) => {
                    assert!(is_audio);
                }
                Some(_) => {}
                None => break,
            }
        }
    })
    .await;
    assert_eq!(
        received_seqs.len(),
        8,
        "expected all 8 loopback RTP packets"
    );

    let sel_a = peer_a
        .selected_candidate()
        .await
        .expect("peer_a selected candidate");
    assert_eq!(sel_a.protocol, "udp");
    assert_eq!(sel_a.candidate_type, "host");

    peer_a.close().await;
    peer_b.close().await;
}

#[tokio::test]
async fn live_rtc_benchmark_with_noxa_webrtc_echo_engine() {
    let tmp = std::env::temp_dir().join(format!("noxa-cb-rtc-loopback-{}", std::process::id()));
    let (cert, fp) = noxa_tlscert::ensure(&tmp, None, None, &[]).expect("tls cert");
    let _ = std::fs::remove_dir_all(&tmp);
    let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .with_no_client_auth()
        .with_single_cert(cert.chain, cert.key)
        .expect("single cert");
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr").to_string();

    let echoed_packets = Arc::new(AtomicUsize::new(0));
    let echoed_bg = Arc::clone(&echoed_packets);
    let reneg_answers = Arc::new(AtomicUsize::new(0));
    let reneg_bg = Arc::clone(&reneg_answers);

    let srv_handle = tokio::spawn(async move {
        let Ok((tcp, _)) = listener.accept().await else {
            return;
        };
        let Ok(mut tls) = acceptor.accept(tcp).await else {
            return;
        };
        let engine = Engine::new_with_network(
            &[],
            false,
            NetworkConfig {
                udp_addr: "127.0.0.1:0".to_owned(),
                ..NetworkConfig::default()
            },
        )
        .expect("webrtc engine");
        let pc = engine.new_peer_connection("c-test").expect("server pc");

        // Echo track added on server side and negotiated via server-initiated
        // renegotiation (MSG_WEBRTC_OFFER -> MSG_WEBRTC_ANSWER), matching the
        // real SFU Echo Test flow.
        let echo_track = pc
            .add_track(
                "echo-stream",
                "c-test|mic",
                false,
                RtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    ..RtpCodecCapability::default()
                },
                true,
            )
            .expect("echo track");
        let echo_writer = Arc::clone(&echo_track);
        let echo_count = Arc::clone(&echoed_bg);
        pc.set_on_track(Arc::new(move |remote: Arc<RemoteTrack>| {
            let writer = Arc::clone(&echo_writer);
            let count = Arc::clone(&echo_count);
            std::thread::spawn(move || {
                while let Some(mut pkt) = remote.read_rtp() {
                    pkt.header.payload_type = MEDIA_OPUS_PAYLOAD_TYPE;
                    if writer.write_rtp_packet(&pkt).is_ok() {
                        count.fetch_add(1, Ordering::Relaxed);
                    }
                }
            });
        }));

        loop {
            let Ok(frame) = read_frame_async(&mut tls).await else {
                break;
            };
            match MessageType(frame.msg_type) {
                MSG_AUTHENTICATE => {
                    let body = serde_json::json!({
                        "ok": true,
                        "client_id": "c-test",
                        "authorization_model": AUTHORIZATION_MODEL_ROLES_V1,
                    });
                    let _ = write_frame_async(
                        &mut tls,
                        MSG_AUTH_RESPONSE,
                        &serde_json::to_vec(&body).unwrap(),
                    )
                    .await;
                }
                MSG_SERVER_INFO_QUERY => {
                    let body = serde_json::json!({
                        "echo_private": true,
                        "echo_channel_id": 7,
                        "version": "live-rtc-echo",
                    });
                    let _ = write_frame_async(
                        &mut tls,
                        MSG_SERVER_INFO_RESPONSE,
                        &serde_json::to_vec(&body).unwrap(),
                    )
                    .await;
                }
                MSG_JOIN_CHANNEL => {
                    let body = serde_json::json!({
                        "client_id": "c-test",
                        "channel_id": 7,
                    });
                    let _ = write_frame_async(
                        &mut tls,
                        MSG_CHANNEL_JOINED,
                        &serde_json::to_vec(&body).unwrap(),
                    )
                    .await;
                }
                MSG_WEBRTC_OFFER => {
                    let offer: serde_json::Value =
                        serde_json::from_slice(&frame.payload).expect("offer json");
                    let offer_sdp = offer["sdp"].as_str().expect("offer sdp");
                    let answer_sdp = pc.handle_offer(offer_sdp).expect("server handle_offer");
                    let ans = serde_json::json!({ "sdp": answer_sdp });
                    let _ = write_frame_async(
                        &mut tls,
                        MSG_WEBRTC_ANSWER,
                        &serde_json::to_vec(&ans).unwrap(),
                    )
                    .await;

                    // Trickle server ICE candidates over control channel.
                    for cand in pc.local_candidates() {
                        let c = serde_json::json!({
                            "candidate": cand.candidate,
                            "sdp_mid": cand.sdp_mid,
                            "sdp_mline_index": cand.sdp_mline_index,
                        });
                        let _ = write_frame_async(
                            &mut tls,
                            MSG_ICE_CANDIDATE,
                            &serde_json::to_vec(&c).unwrap(),
                        )
                        .await;
                    }

                    // Send a renegotiation offer to verify handle_remote_offer end-to-end.
                    let reneg_sdp = pc.create_offer().expect("server reneg offer");
                    let reneg = serde_json::json!({ "sdp": reneg_sdp });
                    let _ = write_frame_async(
                        &mut tls,
                        MSG_WEBRTC_OFFER,
                        &serde_json::to_vec(&reneg).unwrap(),
                    )
                    .await;
                }
                MSG_WEBRTC_ANSWER => {
                    let ans: serde_json::Value =
                        serde_json::from_slice(&frame.payload).expect("answer json");
                    if let Some(sdp) = ans["sdp"].as_str() {
                        pc.handle_answer(sdp).expect("server handle_answer");
                        reneg_bg.fetch_add(1, Ordering::SeqCst);
                    }
                }
                _ => {}
            }
        }
        pc.close();
        engine.close();
    });

    let phases = Arc::new(Mutex::new(Vec::<String>::new()));
    let phases_cb = Arc::clone(&phases);
    let progress = Some(Arc::new(move |p: Progress| {
        phases_cb.lock().unwrap().push(p.phase);
    }) as Arc<dyn Fn(Progress) + Send + Sync>);

    let result = run_with_peer(
        Options {
            address: addr,
            fingerprint: fp,
            server_password: String::new(),
        },
        progress,
        Duration::from_millis(350),
        Duration::from_millis(150),
        &RtcMediaPeerFactory::loopback(),
    )
    .await
    .expect("live rtc benchmark failed");

    let _ = tokio::time::timeout(Duration::from_secs(2), srv_handle).await;

    assert!(
        result.sent >= 10,
        "expected >=10 sent packets, got {}",
        result.sent
    );
    assert!(
        result.returned > 0,
        "expected returned RTP packets over live ICE/DTLS/SRTP, got 0 (echoed={})",
        echoed_packets.load(Ordering::Relaxed)
    );
    assert!(result.round_trip.is_some(), "expected real RTT measurement");
    assert_eq!(result.protocol, "udp");
    assert_eq!(result.candidate_type, "host");
    assert_eq!(result.server_version, "live-rtc-echo");
    assert_eq!(reneg_answers.load(Ordering::SeqCst), 1);

    let seen = phases.lock().unwrap();
    assert!(seen.iter().any(|p| p == "connecting"));
    assert!(seen.iter().any(|p| p == "running"));
    assert!(seen.iter().any(|p| p == "draining"));
}
