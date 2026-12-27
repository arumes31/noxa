//! Comprehensive unit tests for `noxa-webrtc` Part 2A modules:
//! `media_delivery`, `scopes`, `remote_ice_policy`, `opus`, `video_limits`,
//! `video_preview`, `video_startup`, `video_ingress_dispatch`, `media_feedback`,
//! `diagnostics`, and `rtp` wire marshal/unmarshal.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io::Cursor;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use image::{ImageFormat, RgbImage};
use noxa_cc::{FEEDBACK_HISTORY_SIZE, PacketStatusChunk, TransportLayerCc};
use noxa_traffic::Counter;
use noxa_webrtc::{
    AudioIngressDiagnostic, ChannelAudio, EchoScope, EmbeddedIpv4, KeyframeRequestOutcome,
    KeyframeRequestReason, MAX_PREVIEW_BYTES, MAX_VIDEO_STARTUP_DEMAND_BPS, MILLISECOND,
    MIME_TYPE_OPUS, MIME_TYPE_RTX, MIME_TYPE_VP8, MediaDelivery, MediaScopeMode, MeteredMediaUdp,
    PREVIEW_ATTEMPT_INTERVAL, PREVIEW_CAPTURE_INTERVAL, REPAIR_RECEIPT_STREAMS,
    REPAIR_RECEIPT_WINDOW, ReceiverRecoveryError, ReceptionReport, RemoteIcePolicy,
    RepairNackFilter, RtcpGoodbye, RtpCodecCapability, RtpHeader, RtpPacket, SECOND, SLOT_CAM,
    SLOT_MIC, SLOT_SCREEN, SelectedStreamRoute, StreamRouteRequest, StreamRouteUnavailableError,
    StreamTimingCoordinator, StreamTimingRequest, Time, VIDEO_RECEIVER_RECOVERY_GROWTH_LIMIT,
    VIDEO_RECEIVER_RECOVERY_INTERVAL, VideoBounds, VideoDispatchLimits, VideoIngressDiagnostic,
    VideoIngressDispatch, VideoLimitsState, VideoPreviewCache, VideoPreviewError,
    VideoReceiverRecoveryState, WhisperConfig, WhisperScopeTable, allow_media_commit,
    bounded_transport_feedback, build_media_commit, clamp_startup_demand,
    compute_stream_route_token, diagnostic_video_rid, embedded_ipv4, evaluate_stream_route,
    gated_media_scope, observe_repair_receipt, rewrite_opus_fmtp, sanitize_offer,
    unannounced_outputs, validate_stream_route_candidate, validate_video_limits,
    video_recording_consumer, voice_server_track_from_report,
};
use noxa_webrtc_nackgen::{NackPair, TransportLayerNack};

fn make_jpeg(width: u32, height: u32) -> Vec<u8> {
    let img = RgbImage::new(width, height);
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, ImageFormat::Jpeg).unwrap();
    buf.into_inner()
}

#[test]
fn rtp_marshal_unmarshal_roundtrip_extensions_csrc_padding() {
    let mut pkt = RtpPacket {
        header: RtpHeader {
            version: 2,
            padding: true,
            marker: true,
            payload_type: 96,
            sequence_number: 65535,
            timestamp: 0x1234_5678,
            ssrc: 0xdead_beef,
            csrc: vec![1, 2, 3],
            padding_size: 4,
            ..RtpHeader::default()
        },
        payload: vec![10, 20, 30, 40, 50],
        padding_size: 4,
    };
    pkt.header.set_extension(3, vec![0xaa, 0xbb]).unwrap();
    let raw = pkt.marshal().unwrap();
    assert_eq!(raw.len(), pkt.marshal_size());
    let decoded = RtpPacket::unmarshal(&raw).unwrap();
    assert_eq!(decoded.header.version, 2);
    assert!(decoded.header.padding);
    assert!(decoded.header.extension);
    assert!(decoded.header.marker);
    assert_eq!(decoded.header.payload_type, 96);
    assert_eq!(decoded.header.sequence_number, 65535);
    assert_eq!(decoded.header.timestamp, 0x1234_5678);
    assert_eq!(decoded.header.ssrc, 0xdead_beef);
    assert_eq!(decoded.header.csrc, vec![1, 2, 3]);
    assert_eq!(decoded.header.get_extension(3), Some(&[0xaa, 0xbb][..]));
    assert_eq!(decoded.payload, vec![10, 20, 30, 40, 50]);
    assert_eq!(decoded.effective_padding_size(), 4);

    let bye = RtcpGoodbye {
        sources: vec![0x1122_3344],
        reason: "recording stopped".to_owned(),
    }
    .marshal()
    .unwrap();
    assert!(bye.len() >= 12);
    assert_eq!(bye.len() % 4, 0);
    assert_eq!(bye[0], 0x81);
    assert_eq!(bye[1], 203);
}

#[test]
fn video_preview_validation_rate_limits_and_revocation() {
    let cache = VideoPreviewCache::new();
    let base = Time::from_unix(1_700_000_000, 0);
    let ok_jpeg = make_jpeg(320, 180);
    let big_jpeg = make_jpeg(641, 360);

    // Wrong slot / empty / oversized
    assert_eq!(
        cache.set_video_preview("pub", SLOT_CAM, 1, &ok_jpeg, base, |_, _, _| true),
        Err(VideoPreviewError::InvalidPreview)
    );
    assert_eq!(
        cache.set_video_preview("pub", SLOT_SCREEN, 1, &[], base, |_, _, _| true),
        Err(VideoPreviewError::InvalidPreview)
    );
    assert_eq!(
        cache.set_video_preview(
            "pub",
            SLOT_SCREEN,
            1,
            &vec![0u8; MAX_PREVIEW_BYTES + 1],
            base,
            |_, _, _| true
        ),
        Err(VideoPreviewError::InvalidPreview)
    );

    // Oversized dimensions
    assert_eq!(
        cache.set_video_preview("pub", SLOT_SCREEN, 1, &big_jpeg, base, |_, _, _| true),
        Err(VideoPreviewError::InvalidDimensions)
    );

    // Attempt throttle (2s)
    assert_eq!(
        cache.set_video_preview(
            "pub",
            SLOT_SCREEN,
            1,
            &ok_jpeg,
            base.add(SECOND),
            |_, _, _| true
        ),
        Err(VideoPreviewError::TooFrequent)
    );

    // Corrupt JPEG bytes
    assert_eq!(
        cache.set_video_preview(
            "pub",
            SLOT_SCREEN,
            1,
            b"not-a-jpeg",
            base.add(PREVIEW_ATTEMPT_INTERVAL),
            |_, _, _| true
        ),
        Err(VideoPreviewError::InvalidDimensions)
    );

    // Revocation during decode (active check returns true first, false second)
    let calls = AtomicUsize::new(0);
    let t_rev = base.add(2 * PREVIEW_ATTEMPT_INTERVAL);
    assert_eq!(
        cache.set_video_preview("pub", SLOT_SCREEN, 1, &ok_jpeg, t_rev, |_, _, _| {
            calls.fetch_add(1, Ordering::SeqCst) == 0
        }),
        Err(VideoPreviewError::PublicationUnavailable)
    );

    // Successful store
    let t_ok = base.add(3 * PREVIEW_ATTEMPT_INTERVAL);
    cache
        .set_video_preview("pub", SLOT_SCREEN, 1, &ok_jpeg, t_ok, |_, _, _| true)
        .unwrap();
    let (bytes, ts_ms) = cache
        .video_preview("pub", SLOT_SCREEN, 1, true)
        .unwrap()
        .unwrap();
    assert_eq!(bytes, ok_jpeg);
    assert_eq!(ts_ms, t_ok.unix_nano() / MILLISECOND);

    // Capture throttle (110s)
    assert_eq!(
        cache.set_video_preview(
            "pub",
            SLOT_SCREEN,
            1,
            &ok_jpeg,
            t_ok.add(10 * SECOND),
            |_, _, _| true
        ),
        Err(VideoPreviewError::TooFrequent)
    );

    // Allowed after 110s
    cache
        .set_video_preview(
            "pub",
            SLOT_SCREEN,
            1,
            &ok_jpeg,
            t_ok.add(PREVIEW_CAPTURE_INTERVAL),
            |_, _, _| true,
        )
        .unwrap();

    // Unauthorized read fails closed
    assert_eq!(
        cache.video_preview("pub", SLOT_SCREEN, 1, false),
        Err(VideoPreviewError::PublicationUnavailable)
    );
}

#[test]
fn video_ingress_dispatch_overflow_expiry_cancel_and_recovery() {
    let base = Time::from_unix(1_700_000_000, 0);
    let clock = Arc::new(Mutex::new(base));
    let emitted = Arc::new(Mutex::new(Vec::<(u16, bool)>::new()));
    let current = Arc::new(AtomicBool::new(true));

    let clock_c = Arc::clone(&clock);
    let emitted_c = Arc::clone(&emitted);
    let current_c = Arc::clone(&current);

    let d = VideoIngressDispatch::new_manual(
        Arc::new(move || current_c.load(Ordering::SeqCst)),
        Arc::new(move |pkt, _, _, lost| {
            emitted_c
                .lock()
                .unwrap()
                .push((pkt.header.sequence_number, lost));
        }),
        Arc::new(move || *clock_c.lock().unwrap()),
        VideoDispatchLimits {
            packets: 2,
            bytes: 1000,
            lifetime: 250 * MILLISECOND,
        },
    );
    let cap = RtpCodecCapability {
        mime_type: MIME_TYPE_VP8.to_owned(),
        clock_rate: 90_000,
        ..RtpCodecCapability::default()
    };
    let mk = |seq: u16| RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 1,
            sequence_number: seq,
            ..RtpHeader::default()
        },
        payload: vec![1, 2, 3, 4],
        padding_size: 0,
    };

    assert!(d.enqueue(&mk(1), &cap));
    assert!(d.enqueue(&mk(2), &cap));
    // Overflow on 3rd packet sets discontinuity gap
    assert!(!d.enqueue(&mk(3), &cap));
    d.discard_recovery(2);

    // Step 1: emits seq 1 cleanly
    assert_eq!(d.step_one(), Some(true));
    // Enqueue seq 4 (carries discontinuity flag from seq 3 overflow)
    assert!(d.enqueue(&mk(4), &cap));
    // Advance clock past lifetime -> seq 2 expires and carries lost forward
    *clock.lock().unwrap() = base.add(300 * MILLISECOND);
    assert_eq!(d.step_one(), Some(true)); // seq 2 expired
    assert_eq!(d.step_one(), Some(true)); // seq 4 emitted with lost=true (was queued at base, also expired? Wait: seq 4 queued at base so expired too!)

    let snap = d.snapshot(base.add(350 * MILLISECOND));
    assert_eq!(snap.overflow_drops, 1);
    assert_eq!(snap.expiry_drops, 2);
    assert_eq!(snap.recovery_drops, 2);
    assert_eq!(*emitted.lock().unwrap(), vec![(1, false)]);

    // Enqueue fresh packet at 350ms and emit with carried lost flag
    *clock.lock().unwrap() = base.add(350 * MILLISECOND);
    assert!(d.enqueue(&mk(5), &cap));
    assert_eq!(d.step_one(), Some(true));
    assert_eq!(*emitted.lock().unwrap(), vec![(1, false), (5, true)]);
    let snap2 = d.snapshot(base.add(350 * MILLISECOND));
    assert_eq!(snap2.discontinuities, 1);

    // Cancel drops queued items and counts cancelled_packets
    assert!(d.enqueue(&mk(6), &cap));
    d.cancel();
    assert!(!d.enqueue(&mk(7), &cap));
    let snap3 = d.snapshot(base.add(350 * MILLISECOND));
    assert_eq!(snap3.cancelled_packets, 1);
}

#[test]
fn video_startup_demand_and_receiver_recovery_budget() {
    assert_eq!(
        clamp_startup_demand([1_500_000.0, 2_500_000.0, -10.0, f64::NAN]),
        4_000_000
    );
    assert_eq!(
        clamp_startup_demand([2_000_000_000.0]),
        MAX_VIDEO_STARTUP_DEMAND_BPS
    );

    let base = Time::from_unix(1_700_000_000, 0);
    let mut rec = VideoReceiverRecoveryState::new();
    assert!(rec.try_begin(base).is_ok());
    assert_eq!(
        rec.try_begin(base.add(VIDEO_RECEIVER_RECOVERY_INTERVAL - MILLISECOND)),
        Err(ReceiverRecoveryError::LimitReached)
    );
    assert!(
        rec.try_begin(base.add(VIDEO_RECEIVER_RECOVERY_INTERVAL))
            .is_ok()
    );
    rec.record_transceiver_growth(2, 2 + VIDEO_RECEIVER_RECOVERY_GROWTH_LIMIT);
    assert_eq!(
        rec.try_begin(base.add(10 * VIDEO_RECEIVER_RECOVERY_INTERVAL)),
        Err(ReceiverRecoveryError::LimitReached)
    );
}

#[test]
fn scopes_media_commit_and_metered_udp() {
    let mut echo = EchoScope::new();
    echo.set_echo_channel(5);
    let mut members: HashMap<i64, BTreeSet<String>> = HashMap::new();
    members.insert(5, BTreeSet::from(["e1".to_owned(), "e2".to_owned()]));
    members.insert(1, BTreeSet::from(["a".to_owned(), "b".to_owned()]));
    let mut client_chan = HashMap::new();
    client_chan.insert("e1".to_owned(), 5);
    client_chan.insert("e2".to_owned(), 5);
    client_chan.insert("a".to_owned(), 1);
    client_chan.insert("b".to_owned(), 1);

    assert!(echo.refresh(&members, &client_chan));
    assert!(!echo.refresh(&members, &client_chan));
    assert!(!echo.echo_publisher_allowed("e1", "e2", &client_chan));
    assert!(echo.echo_publisher_allowed("e1", "e1", &client_chan));
    assert!(echo.echo_publisher_allowed("a", "b", &client_chan));

    let mut whispers = BTreeMap::new();
    whispers.insert(
        "a".to_owned(),
        WhisperConfig {
            active: true,
            clients: BTreeSet::from(["b".to_owned()]),
            ..WhisperConfig::default()
        },
    );
    let mut wt = WhisperScopeTable::new();
    wt.refresh(&mut whispers, &echo, &members, &client_chan);
    let rev = wt.scope_of("a").unwrap().revision;

    let live = Arc::new(AtomicBool::new(true));
    let delivery = MediaDelivery {
        source_live: Some(Arc::clone(&live)),
        sender_id: "a".to_owned(),
        recipient_id: "b".to_owned(),
        slot: SLOT_MIC.to_owned(),
        whisper: true,
        whisper_revision: rev,
        ..MediaDelivery::default()
    };
    let mut ran = false;
    let (busy, res) = gated_media_scope(
        &echo,
        &wt,
        |_| true,
        &delivery,
        MediaScopeMode::Try,
        || {
            ran = true;
            Ok(())
        },
    );
    assert!(!busy && res.is_ok() && ran);

    // Source retirement blocks final write
    live.store(false, Ordering::SeqCst);
    ran = false;
    let (_, _) = gated_media_scope(
        &echo,
        &wt,
        |_| true,
        &delivery,
        MediaScopeMode::Wait,
        || {
            ran = true;
            Ok(())
        },
    );
    assert!(!ran);

    // MediaCommit helper
    let commit = build_media_commit(delivery.clone(), None, |_, w| w());
    let mut committed = false;
    commit(&mut || {
        committed = true;
        Ok(())
    })
    .unwrap();
    assert!(committed);
    let allow = allow_media_commit();
    allow(&mut || Ok(())).unwrap();

    // video_recording_consumer & unannounced_outputs
    assert!(video_recording_consumer(
        "rec:1",
        SLOT_CAM,
        true,
        true,
        true,
        SLOT_SCREEN
    ));
    assert!(!video_recording_consumer(
        "rec:1",
        SLOT_CAM,
        true,
        true,
        false,
        SLOT_SCREEN
    ));
    assert!(video_recording_consumer(
        "rec:1",
        SLOT_SCREEN,
        true,
        true,
        false,
        SLOT_SCREEN
    ));
    assert_eq!(
        unannounced_outputs([("s1", "t1"), ("s2", "t2")], "a=msid:s1 t1\r\n"),
        1
    );
    let (san, rem) = sanitize_offer(
        &HashSet::from(["noxa-keep t1".to_owned()]),
        "v=0\nm=video 9 UDP/TLS/RTP/SAVPF 96\na=msid:noxa-drop t2\na=ssrc:1 cname:x\n",
    );
    assert!(rem && !san.contains("noxa-drop"));

    // MeteredMediaUdp counts real loopback bytes
    let counter = Arc::new(Counter::new());
    let recv_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let dst = recv_sock.local_addr().unwrap();
    let send_sock = UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0)).unwrap();
    let metered_send = MeteredMediaUdp::new(send_sock, Some(Arc::clone(&counter)));
    let metered_recv = MeteredMediaUdp::new(recv_sock, Some(Arc::clone(&counter)));
    metered_send.send_to(b"hello-rtp", dst).unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = metered_recv.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"hello-rtp");
    let snap = counter.snapshot();
    assert_eq!(snap.in_bytes, 9);
    assert_eq!(snap.out_bytes, 9);
}

#[test]
fn diagnostics_stream_timing_coordinator_and_nack_limits() {
    let base = Time::from_unix(1_700_000_000, 0);
    assert!(diagnostic_video_rid(""));
    assert!(diagnostic_video_rid("f"));
    assert!(!diagnostic_video_rid("x"));

    let vd = VideoIngressDiagnostic::new(123, base);
    vd.record_keyframe_request(
        KeyframeRequestReason::H264Assembly,
        KeyframeRequestOutcome::Requested,
        Some(base),
    );
    assert_eq!(
        vd.keyframe_request_snapshot()
            .unwrap()
            .h264_assembly
            .requests,
        1
    );

    let ad = AudioIngressDiagnostic::new(1, base);
    assert!(ad.snapshot(base).is_none());
    let p = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 10,
            timestamp: u32::MAX - 100,
            ..RtpHeader::default()
        },
        payload: vec![1, 2, 3],
        padding_size: 0,
    };
    ad.observe(&p, base);
    let mut p2 = p.clone();
    p2.header.timestamp = p.header.timestamp.wrapping_add(960); // wraps across 2^32 (+960 ticks = 20ms)
    ad.observe(&p2, base.add(20 * MILLISECOND));
    let asnap = ad.snapshot(base.add(20 * MILLISECOND)).unwrap();
    assert!((asnap.jitter_ms).abs() < 1e-6);

    let track = voice_server_track_from_report(
        "pub",
        SLOT_MIC,
        &ReceptionReport {
            ssrc: 10,
            fraction_lost: 128,
            total_lost: 0x00ff_ffff,
            jitter: 96,
            last_sender_report: 0,
            delay: 0,
        },
        base,
        base.add(20 * SECOND),
    );
    assert_eq!(track.packets_lost, -1);
    assert!((track.fraction_lost - 0.5).abs() < 1e-9);
    assert!((track.jitter_ms - 2.0).abs() < 1e-9);
    assert!(track.stale);

    // Stream route & timing coordinator
    let local = validate_stream_route_candidate(1, "198.51.100.1", 5000, "udp", "host").unwrap();
    let remote = validate_stream_route_candidate(1, "203.0.113.2", 6000, "udp", "srflx").unwrap();
    let sel = SelectedStreamRoute {
        peer_id: "pc-1".to_owned(),
        local_ufrag: "lu".to_owned(),
        remote_ufrag: "ru".to_owned(),
        local: local.clone(),
        remote: remote.clone(),
    };
    let req = StreamRouteRequest {
        publisher_id: "pub".to_owned(),
        slot: SLOT_SCREEN.to_owned(),
        generation: 1,
        ssrc: 77,
        route_token: String::new(),
    };
    let tok = compute_stream_route_token(&req, &sel);
    let diag = evaluate_stream_route(&req, 1, "f", 1000, base, || Ok(sel.clone())).unwrap();
    assert_eq!(diag.route_token, tok);

    let coord = StreamTimingCoordinator::new();
    let treq = StreamTimingRequest {
        route: StreamRouteRequest {
            route_token: tok,
            ..req
        },
        peer_id: "pc-1".to_owned(),
        ingress_started_at: 1000,
    };
    let armed = coord
        .handle_action(treq.clone(), "arm", base, |_| Ok(diag.clone()))
        .unwrap();
    assert_eq!(armed.reason, "recording");
    // Second arm fails while active
    assert_eq!(
        coord
            .handle_action(treq.clone(), "arm", base, |_| Ok(diag.clone()))
            .unwrap_err(),
        StreamRouteUnavailableError
    );
    // Read with route mismatch stops with route_changed
    let read_res = coord
        .handle_action(treq.clone(), "read", base.add(SECOND), |_| {
            Err(StreamRouteUnavailableError)
        })
        .unwrap();
    assert_eq!(read_res.reason, "route_changed");

    // RepairNackFilter stream cap & non-video ignore & backward jump reset
    let f = RepairNackFilter::new();
    assert!(f.bind_remote_stream(1, MIME_TYPE_OPUS).is_none());
    assert!(f.bind_remote_stream(1, MIME_TYPE_RTX).is_none());
    let tok0 = f.bind_remote_stream(1, MIME_TYPE_VP8).unwrap();
    for ssrc in 2..=(REPAIR_RECEIPT_STREAMS as u32) {
        assert!(f.bind_remote_stream(ssrc, MIME_TYPE_VP8).is_some());
    }
    assert!(f.bind_remote_stream(9999, MIME_TYPE_VP8).is_none());

    let mut cur = None;
    let pkt_hi = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 1,
            sequence_number: 5000,
            ..RtpHeader::default()
        },
        payload: vec![1],
        padding_size: 0,
    };
    observe_repair_receipt(&mut cur, &pkt_hi, Some(&tok0), 0);
    // Large backward jump (>= REPAIR_RECEIPT_WINDOW) resets receipt window
    let pkt_old = RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc: 1,
            sequence_number: 5000u16
                .wrapping_sub(REPAIR_RECEIPT_WINDOW as u16)
                .wrapping_sub(10),
            ..RtpHeader::default()
        },
        payload: vec![1],
        padding_size: 0,
    };
    observe_repair_receipt(&mut cur, &pkt_old, Some(&tok0), 0);
    let nack = TransportLayerNack {
        sender_ssrc: 1,
        media_ssrc: 1,
        nacks: vec![NackPair {
            packet_id: 5000,
            lost_packets: 0,
        }],
    };
    // Because window was cleared, seq 5000 is NOT suppressed
    assert_eq!(f.filter_nack(&nack), Some(nack));

    // bounded_transport_feedback rejects out-of-range status count
    let bad_fb = TransportLayerCc {
        packet_status_count: (FEEDBACK_HISTORY_SIZE + 1) as u16,
        packet_chunks: vec![PacketStatusChunk::RunLength {
            packet_status_symbol: 1,
            run_length: 1,
        }],
        ..TransportLayerCc::default()
    };
    assert!(bounded_transport_feedback(&bad_fb, 1000).is_none());

    // Misc policy / embedded_ipv4 / opus / limits sanity
    assert_eq!(
        embedded_ipv4("64:ff9b:1::1".parse::<Ipv6Addr>().unwrap()),
        EmbeddedIpv4::RefusedLocalNat64
    );
    let pol = RemoteIcePolicy::new(&["10.0.0.0/8"], false).unwrap();
    assert!(pol.permits(IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))));
    assert!(ChannelAudio::default().is_zero());
    assert!(
        rewrite_opus_fmtp("v=0\nm=video 9 RTP/AVP 96\n", ChannelAudio::default())
            .contains("m=video")
    );
    let lim = VideoLimitsState::new();
    assert!(validate_video_limits(0, VideoBounds::default()).is_ok());
    lim.set_video_bitrate_limit(8_000).unwrap();
    assert!(lim.allow_video_packet("a", true, 500, base));
}
