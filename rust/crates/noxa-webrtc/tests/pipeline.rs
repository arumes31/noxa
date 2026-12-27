//! Comprehensive unit & integration tests mirroring Go's `internal/webrtc`
//! tests across all ported Part 1 core media-pipeline modules.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use noxa_webrtc::{
    AudioContinuity, EgressScopeMode, GOP_BACKFILL_MAX, GOP_CACHE_MAX_AGE, GOP_CACHE_MAX_BYTES,
    GOP_CACHE_MAX_DRAIN, GOP_CACHE_MAX_PACKETS, GOP_REFILL_INTERVAL, GOP_REFILL_TIMEOUT,
    GopBackfillQueue, GopCache, GopRefillTracker, GopUnit, H264_ACCESS_UNIT_BYTES,
    H264_ACCESS_UNIT_NALS, H264_ACCESS_UNIT_PACKETS, H264_DISCONTINUITY_SEQUENCE,
    H264_DISCONTINUITY_SSRC, H264_DISCONTINUITY_TIMESTAMP, H264_FORWARD_IDLE_WAIT,
    H264_FORWARD_MAX_WAIT, H264BoundsInspector, H264ForwardFrame, H264RejectReason,
    H265ForwardFrame, KEYFRAME_REQUEST_WINDOW, LocalSendStats, MEDIA_AUDIO_BYTES,
    MEDIA_AUDIO_PACKETS, MEDIA_EGRESS_RETRY_MAX, MEDIA_INPUT_BIN, MEDIA_PACER_BYTES,
    MEDIA_PACER_INITIAL_PACKETS, MEDIA_PACER_LIFETIME, MEDIA_PACER_PACKETS,
    MEDIA_RTX_SEQUENCE_STATES, MEDIA_SOCKET_WRITE_TIMEOUT, MEDIA_TICKET_LIFETIME,
    MEDIA_VIDEO_TICKET_LIFETIME, MILLISECOND, MIME_TYPE_H264, MIME_TYPE_H265, MIME_TYPE_RTX,
    MIME_TYPE_VP8, MediaDelivery, MediaEgressRegistry, MediaEgressStream, MediaPacer,
    MediaPacketKind, MediaTerminalDropReason, MediaTicket, PacedStreamConfig, PacerError,
    PublisherAccess, RtpCodecCapability, RtpCodecParameters, RtpHeader, RtpPacket, SECOND,
    SLOT_CAM, SLOT_MIC, SLOT_SCREEN, SLOT_SCREEN_AUDIO, SOURCE_TIMING_MAX_AGE, SenderReport,
    SourceTimingMapping, SourceTimingTable, StartupOutputState, StreamRouteRequest,
    StreamTimingDiagnostics, StreamTimingRequest, TIMING_GENERATION_HOLDOFF, TIMING_TRANSPORT_URI,
    Time, TwccChunk, TwccFeedback, TwccRecvDelta, UPSTREAM_READ_STAGE_THRESHOLD,
    UPSTREAM_TIMING_DURATION, UPSTREAM_TIMING_MAX_BYTES, UpstreamTimingSession,
    VIDEO_REORDER_BYTES, VIDEO_REORDER_PACKETS, VIDEO_REORDER_WAIT, VideoBounds, VideoContinuity,
    VideoH264RejectDiagnostics, VideoPacerDiagnostics, VideoPublication, VideoReorder,
    VideoStageCounter, VideoWatchError, VideoWatchManager, Vp8BoundsInspector, WATCH_STARTUP_TRIES,
    WriteErrorKind, adaptive_video_repair_wait, admitted_h264_codec, admitted_h265_level,
    admitted_video_formats, copy_timing_feedback, gop_cacheable, inject_gop, is_video_padding,
    ntp_add, ntp_duration, parse_h264_pps, parse_h264_sps, queued_repair_key, rtp_sequence_delta,
    rtp_ticks, server_clock_report, timing_extension_id, valid_h264_temporal_prefix,
};

fn pkt(ssrc: u32, seq: u16, ts: u32, marker: bool, payload: &[u8]) -> RtpPacket {
    RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc,
            sequence_number: seq,
            timestamp: ts,
            marker,
            ..RtpHeader::default()
        },
        payload: payload.to_vec(),
        padding_size: 0,
    }
}

fn pad(ssrc: u32, seq: u16, ts: u32) -> RtpPacket {
    RtpPacket {
        header: RtpHeader {
            version: 2,
            ssrc,
            sequence_number: seq,
            timestamp: ts,
            padding: true,
            padding_size: 1,
            ..RtpHeader::default()
        },
        payload: Vec::new(),
        padding_size: 0,
    }
}

fn hevc_nal(kind: u8, first: bool) -> Vec<u8> {
    vec![kind << 1, 1, if first { 0x80 } else { 1 }]
}

fn hevc_ap(nals: &[Vec<u8>]) -> Vec<u8> {
    let mut b = vec![48 << 1, 1];
    for n in nals {
        b.extend_from_slice(&(n.len() as u16).to_be_bytes());
        b.extend_from_slice(n);
    }
    b
}

fn hevc_key(kind: u8) -> Vec<u8> {
    hevc_ap(&[
        hevc_nal(32, false),
        hevc_nal(33, false),
        hevc_nal(34, false),
        hevc_nal(kind, true),
    ])
}

fn ue_bits(value: u32) -> String {
    let n = value + 1;
    let mut b = String::new();
    let mut x = n;
    while x > 1 {
        b.push('0');
        x >>= 1;
    }
    let mut bit = 31i32;
    while bit >= 0 {
        if (n >> bit) != 0 {
            while bit >= 0 {
                b.push(if (n & (1 << bit)) != 0 { '1' } else { '0' });
                bit -= 1;
            }
            break;
        }
        bit -= 1;
    }
    b
}

fn pack_bits(bits: &str) -> Vec<u8> {
    let full = format!("{bits}1");
    let mut out = vec![0u8; full.len().div_ceil(8)];
    for (i, ch) in full.bytes().enumerate() {
        if ch == b'1' {
            out[i / 8] |= 1 << (7 - i % 8);
        }
    }
    out
}

fn test_h264_sps(width: u32, height: u32) -> Vec<u8> {
    let mut bits = format!(
        "{}{}{}{}{}{}{}{}",
        ue_bits(0),
        ue_bits(0),
        ue_bits(2),
        ue_bits(1),
        "0",
        ue_bits(width.div_ceil(16) - 1),
        ue_bits(height.div_ceil(16) - 1),
        "11"
    );
    if !width.is_multiple_of(16) || !height.is_multiple_of(16) {
        let crop_r = (width.div_ceil(16) * 16 - width) / 2;
        let crop_b = (height.div_ceil(16) * 16 - height) / 2;
        bits.push('1');
        bits.push_str(&ue_bits(0));
        bits.push_str(&ue_bits(crop_r));
        bits.push_str(&ue_bits(0));
        bits.push_str(&ue_bits(crop_b));
    } else {
        bits.push('0');
    }
    bits.push('0'); // no VUI
    let mut out = vec![0x67, 66, 0xe0, 31];
    out.extend_from_slice(&pack_bits(&bits));
    out
}

fn vp8_key_pkt(seq: u16, ts: u32, w: u16, h: u16) -> RtpPacket {
    let mut p = vec![
        0x10,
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
    p.push(0);
    pkt(42, seq, ts, true, &p)
}

fn vp8_delta_pkt(seq: u16, ts: u32) -> RtpPacket {
    pkt(42, seq, ts, true, &[0x10, 0x11, 0x00, 0x00, 0x01])
}

// ============================================================================
// 1. H.264 & H.265 Forwarding, Codec Admission, Bounds & Continuity
// ============================================================================

#[test]
fn h264_forward_complete_and_owned() {
    let now = Time::from_unix(100, 0);
    let mut frame = H264ForwardFrame::new(false);
    let mut cfg = pkt(7, 1, 90, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 2]);
    let r1 = frame.push(&cfg, now);
    assert!(r1.packets.is_empty() && !r1.lost);
    cfg.payload[4] = 99; // mutate caller's buffer
    let r2 = frame.push(&pkt(7, 2, 90, false, &[0x7c, 0x85, 3]), now);
    assert!(r2.packets.is_empty() && !r2.lost);
    let r3 = frame.push(&pkt(7, 3, 90, true, &[0x7c, 0x45, 4]), now);
    assert_eq!(r3.packets.len(), 3);
    assert!(r3.keyframe && !r3.lost);
    assert_eq!(r3.packets[0].payload[4], 1);
}

#[test]
fn h264_forward_paced_keyframe_and_time_bounds() {
    let now = Time::from_unix(100, 0);
    let mut frame = H264ForwardFrame::new(false);
    let mut cont = VideoContinuity::new();
    frame.push(
        &pkt(7, 100, 90, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 1]),
        now,
    );
    for idx in 1u16..=32 {
        let mut fu = 5u8;
        if idx == 1 {
            fu |= 0x80;
        }
        if idx == 32 {
            fu |= 0x40;
        }
        let res = frame.push(
            &pkt(7, 100 + idx, 90, idx == 32, &[0x7c, fu, 1]),
            now.add(i64::from(idx) * 30 * MILLISECOND),
        );
        assert!(!res.lost);
        if idx < 32 {
            assert!(res.packets.is_empty());
        } else {
            assert_eq!(res.packets.len(), 33);
            assert!(res.keyframe);
            for (i, p) in res.packets.iter().enumerate() {
                let wire = cont
                    .translate_h264(p, now.add(SECOND), res.keyframe && i == 0)
                    .unwrap();
                assert_eq!(wire.header.sequence_number, 100 + i as u16);
            }
        }
    }

    // Idle, trickle (age), and padding-only trickle bounds
    for mode in ["idle", "trickle", "padding"] {
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let rc = Arc::clone(&reasons);
        let mut f = H264ForwardFrame::new(false).with_on_reject(move |r, _| {
            rc.lock().unwrap().push(r);
        });
        f.push(&pkt(7, 1, 90, false, &[0x7c, 0x81, 1]), now);
        let expected = match mode {
            "idle" => {
                f.push(
                    &pkt(7, 2, 90, true, &[0x7c, 0x41, 1]),
                    now.add(H264_FORWARD_IDLE_WAIT + MILLISECOND),
                );
                H264RejectReason::Idle
            }
            "trickle" => {
                for i in 1..=(H264_FORWARD_MAX_WAIT / (100 * MILLISECOND) + 1) {
                    if !reasons.lock().unwrap().is_empty() {
                        break;
                    }
                    f.push(
                        &pkt(7, (i + 1) as u16, 90, false, &[0x7c, 1, 1]),
                        now.add(i * 100 * MILLISECOND),
                    );
                }
                H264RejectReason::Age
            }
            _ => {
                for i in 1..=(H264_FORWARD_MAX_WAIT / (100 * MILLISECOND) + 1) {
                    if !reasons.lock().unwrap().is_empty() {
                        break;
                    }
                    f.push(&pad(7, (i + 1) as u16, 0), now.add(i * 100 * MILLISECOND));
                }
                H264RejectReason::Idle
            }
        };
        assert_eq!(reasons.lock().unwrap()[0], expected);
        assert_eq!(f.buffered_packets(), 0);
    }
}

#[test]
fn h264_forward_rejected_unit_suppresses_later_slices_and_recovers() {
    let now = Time::from_unix(200, 0);
    for cause in [
        "gap",
        "malformed",
        "idle",
        "age",
        "capacity",
        "first_malformed",
    ] {
        for recovery in ["next_timestamp", "new_source"] {
            let mut f = H264ForwardFrame::new(false);
            let mut t = now;
            if cause != "first_malformed" {
                f.push(&pkt(7, 1, 90, false, &[0x7c, 0x85, 1]), t);
            }
            let mut broken = pkt(7, 2, 90, false, &[0x7c, 0x45, 1]);
            match cause {
                "gap" => broken.header.sequence_number = 3,
                "malformed" | "first_malformed" => broken.payload = vec![0xff],
                "idle" => t = t.add(H264_FORWARD_IDLE_WAIT + MILLISECOND),
                "age" => t = t.add(H264_FORWARD_MAX_WAIT + MILLISECOND),
                "capacity" => broken.payload = vec![0u8; H264_ACCESS_UNIT_BYTES],
                _ => unreachable!(),
            }
            let r = f.push(&broken, t);
            assert!(r.packets.is_empty() && r.lost, "{cause}/{recovery}");
            let seq = broken.header.sequence_number.wrapping_add(1);
            let pr = f.push(&pad(7, seq, 180), t);
            assert_eq!(pr.packets.len(), 1);
            assert!(is_video_padding(&pr.packets[0]));
            for (idx, payload) in [[0x7c, 0x85, 2], [0x7c, 0x45, 3]].iter().enumerate() {
                let leak = f.push(&pkt(7, seq + 1 + idx as u16, 90, idx == 1, payload), t);
                assert!(leak.packets.is_empty() && !leak.keyframe);
            }
            let mut next = pkt(
                7,
                seq + 3,
                180,
                true,
                &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 1, 0, 2, 0x65, 1],
            );
            if recovery == "new_source" {
                next.header.ssrc = 8;
                next.header.timestamp = 90;
            }
            let rec = f.push(&next, t);
            assert_eq!(rec.packets.len(), 1);
            assert!(rec.keyframe && !rec.lost);
        }
    }
}

#[test]
fn h264_forward_encrypted_nal14_and_discontinuity_masks() {
    let now = Time::from_unix(300, 0);
    let mut clear = H264ForwardFrame::new(false);
    assert!(
        clear
            .push(&pkt(7, 1, 90, true, &[0x0e, 0xc0, 0x80, 0x03, 0x00]), now)
            .lost
    );

    let mut enc = H264ForwardFrame::new(true);
    let r = enc.push(&pkt(7, 1, 90, true, &[0x0e, 0xc0, 0x80, 0x03, 0x00]), now);
    assert!(!r.lost && r.packets.len() == 1);

    let mut diag = VideoH264RejectDiagnostics::default();
    diag.record(
        H264RejectReason::Discontinuity,
        H264_DISCONTINUITY_SSRC | H264_DISCONTINUITY_TIMESTAMP | H264_DISCONTINUITY_SEQUENCE,
    );
    assert_eq!(diag.discontinuity, 1);
    assert_eq!(diag.discontinuity_masks[6], 1);
}

#[test]
fn h265_forward_all_irap_kinds_malformed_and_bounds() {
    let now = Time::from_unix(400, 0);
    for kind in 16u8..=21 {
        let mut f = H265ForwardFrame::new();
        let mut cfg = pkt(
            7,
            65534,
            90,
            false,
            &hevc_ap(&[
                hevc_nal(32, false),
                hevc_nal(33, false),
                hevc_nal(34, false),
            ]),
        );
        assert!(f.push(&cfg, now).packets.is_empty());
        cfg.payload[6] = 99;
        assert!(
            f.push(&pkt(7, 65535, 90, false, &[98, 1, 0x80 | kind, 0x80]), now)
                .packets
                .is_empty()
        );
        let res = f.push(&pkt(7, 0, 90, true, &[98, 1, 0x40 | kind, 2]), now);
        assert_eq!(res.packets.len(), 3);
        assert!(res.keyframe && !res.lost);
        assert_eq!(res.packets[0].payload[6], 1);
    }

    // Malformed payloads
    let bad_payloads: Vec<Vec<u8>> = vec![
        vec![38],
        vec![0x80 | 38, 1, 0x80],
        vec![38, 0, 0x80],
        vec![38, 9, 0x80],
        vec![96, 1],
        hevc_ap(&[hevc_nal(19, true)]),
        vec![96, 1, 0],
        vec![96, 1, 0, 9, 38, 1, 0x80],
        hevc_ap(&[hevc_nal(32, false), vec![96, 1, 1]]),
        hevc_ap(&[hevc_nal(32, false), vec![98, 1, 0x81, 0x80]]),
        vec![100, 1, 0, 0],
        hevc_nal(22, true),
        vec![98, 1, 0x93],
        vec![98, 1, 0xd3, 0x80],
        vec![98, 1, 0x53, 1],
        hevc_nal(19, false),
        vec![38, 2, 0x80],
        vec![64, 2, 1],
        vec![66, 2, 1],
    ];
    for data in bad_payloads {
        let mut f = H265ForwardFrame::new();
        let res = f.push(&pkt(7, 1, 90, true, &data), now);
        assert!(res.packets.is_empty() && !res.keyframe && res.lost);
    }

    // Packet & NAL count caps
    let mut f = H265ForwardFrame::new();
    f.push(&pkt(7, 4, 180, false, &[98, 1, 0x81, 0x80]), now);
    for i in 1..=H264_ACCESS_UNIT_PACKETS {
        let res = f.push(&pad(7, (i + 4) as u16, 0), now);
        assert!(res.packets.is_empty());
        assert_eq!(res.lost, i == H264_ACCESS_UNIT_PACKETS);
    }
    assert_eq!(f.buffered_packets(), 0);
    assert_eq!(f.buffered_bytes(), 0);

    let many_nals: Vec<Vec<u8>> = (0..=H264_ACCESS_UNIT_NALS)
        .map(|_| hevc_nal(39, false))
        .collect();
    let mut f2 = H265ForwardFrame::new();
    let res = f2.push(&pkt(7, 1, 90, true, &hevc_ap(&many_nals)), now);
    assert!(res.packets.is_empty() && res.lost);
}

#[test]
fn h265_rasl_dropped_only_for_fresh_viewers() {
    let now = Time::from_unix(500, 0);
    let mut fresh = VideoContinuity::new();
    let mut existing = VideoContinuity {
        seen: true,
        ssrc: 7,
        sequence: 9,
        ..VideoContinuity::default()
    };
    let cra = vec![pkt(7, 10, 900, true, &hevc_key(21))];
    assert!(fresh.begin_h265_frame(&cra, true));
    assert!(existing.begin_h265_frame(&cra, true));
    assert!(fresh.translate_h265(&cra[0], now, true).is_some());
    assert!(existing.translate_h265(&cra[0], now, true).is_some());

    let rasl = vec![pkt(7, 11, 990, true, &hevc_nal(9, true))];
    assert!(!fresh.begin_h265_frame(&rasl, false));
    assert!(existing.begin_h265_frame(&rasl, false));
    let out_ex = existing.translate_h265(&rasl[0], now, false).unwrap();
    assert_eq!(out_ex.header.sequence_number, 11);

    let trail = vec![pkt(7, 12, 1080, true, &hevc_nal(1, true))];
    assert!(fresh.begin_h265_frame(&trail, false));
    let out_fr = fresh.translate_h265(&trail[0], now, false).unwrap();
    // Sequence gap from dropped RASL closed seamlessly: 10 -> 11
    assert_eq!(out_fr.header.sequence_number, 11);
}

#[test]
fn h264_bounds_inspector_encrypted_and_codec_admission() {
    let now = Time::from_unix(600, 0);
    let sps = test_h264_sps(640, 360);
    let pps = vec![0x68, 0xce, 0x3c, 0x80];
    let (sid, parsed_sps) = parse_h264_sps(
        &sps,
        VideoBounds {
            width: 1280,
            height: 720,
        },
    )
    .unwrap();
    assert_eq!((sid, parsed_sps.width, parsed_sps.height), (0, 640, 360));
    assert!(parse_h264_pps(&pps).is_ok());

    // Encrypted inspector with NAL 14 temporal prefix + LiveKit trailer (IV len 12, kid <= 15)
    let mut enc_insp = H264BoundsInspector::new(
        VideoBounds {
            width: 1280,
            height: 720,
        },
        true,
    );
    let mut cipher_idr = vec![0x65; 40];
    cipher_idr[38] = 12;
    cipher_idr[39] = 0;
    let prefix = vec![0x0e, 0xc0, 0x80, 0x03, 0x00];
    assert!(valid_h264_temporal_prefix(&prefix));
    assert!(
        enc_insp
            .push(Some(&pkt(1, 1, 90, false, &sps)), now)
            .unwrap()
            .is_none()
    );
    assert!(
        enc_insp
            .push(Some(&pkt(1, 2, 90, false, &pps)), now)
            .unwrap()
            .is_none()
    );
    assert!(
        enc_insp
            .push(Some(&pkt(1, 3, 90, false, &prefix)), now)
            .unwrap()
            .is_none()
    );
    let au = enc_insp
        .push(Some(&pkt(1, 4, 90, true, &cipher_idr)), now)
        .unwrap()
        .unwrap();
    assert!(au.keyframe);
    assert_eq!((au.width, au.height), (640, 360));

    // Codec parameter filtering with RTX companion retention
    let codecs = vec![
        RtpCodecParameters {
            payload_type: 96,
            capability: RtpCodecCapability {
                mime_type: MIME_TYPE_VP8.to_owned(),
                clock_rate: 90_000,
                ..RtpCodecCapability::default()
            },
        },
        RtpCodecParameters {
            payload_type: 97,
            capability: RtpCodecCapability {
                mime_type: MIME_TYPE_RTX.to_owned(),
                clock_rate: 90_000,
                sdp_fmtp_line: "apt=96".to_owned(),
                ..RtpCodecCapability::default()
            },
        },
        RtpCodecParameters {
            payload_type: 102,
            capability: RtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90_000,
                sdp_fmtp_line: "packetization-mode=1;profile-level-id=42001f".to_owned(),
                ..RtpCodecCapability::default()
            },
        },
        RtpCodecParameters {
            payload_type: 103,
            capability: RtpCodecCapability {
                mime_type: MIME_TYPE_RTX.to_owned(),
                clock_rate: 90_000,
                sdp_fmtp_line: "apt=102".to_owned(),
                ..RtpCodecCapability::default()
            },
        },
        RtpCodecParameters {
            payload_type: 104,
            capability: RtpCodecCapability {
                mime_type: MIME_TYPE_H265.to_owned(),
                clock_rate: 90_000,
                sdp_fmtp_line:
                    "profile-id=1;tier-flag=0;level-id=120;tx-mode=SRST;sprop-max-don-diff=0"
                        .to_owned(),
                ..RtpCodecCapability::default()
            },
        },
    ];
    let all = admitted_video_formats(&codecs, false);
    assert_eq!(all.len(), 5);
    let vp8_only = admitted_video_formats(&codecs, true);
    assert_eq!(vp8_only.len(), 2);
    assert_eq!(vp8_only[0].payload_type, 96);
    assert_eq!(vp8_only[1].payload_type, 97);
    assert!(admitted_h264_codec(&codecs[2].capability));
    assert_eq!(admitted_h265_level(&codecs[4].capability), Some(120));
}

// ============================================================================
// 2. Video Reorder Buffer & GOP Cache
// ============================================================================

#[test]
fn video_reorder_high_bitrate_50mbps_wrap_and_pressure() {
    let packet_bytes = 1200usize;
    let bitrate = 50_000_000i64;
    let repair_delay = 2400 * MILLISECOND;
    let interval = SECOND * packet_bytes as i64 * 8 / bitrate;
    let count = (repair_delay / interval) as usize;
    let packets_per_frame = (bitrate / (60 * packet_bytes as i64 * 8)).max(1) as usize;
    let first: u16 = 65000;
    let now = Time::from_unix(1, 0);

    let mut queue = VideoReorder::new();
    let mut inspector = Vp8BoundsInspector::new(VideoBounds {
        width: 1920,
        height: 1080,
    });
    let mut delivered = Vec::new();
    let mut decodable = Vec::new();

    let mut emit = |p: RtpPacket, _: String| {
        delivered.push(p.header.sequence_number);
        if inspector.accept(&p) {
            decodable.push(p.header.sequence_number);
        }
    };

    queue.push(
        &vp8_key_pkt(first, 1, 1920, 1080),
        MIME_TYPE_VP8,
        now,
        &mut emit,
    );
    let make_pkt = |index: usize| -> RtpPacket {
        let frame = index / packets_per_frame;
        let offset = index % packets_per_frame;
        let mut payload = vec![0u8; packet_bytes - 12];
        if offset == 0 {
            payload[0] = 0x10;
        }
        payload[1] = 0x11;
        pkt(
            42,
            first.wrapping_add(1).wrapping_add(index as u16),
            ((frame + 1) * 1500 + 1) as u32,
            offset == packets_per_frame - 1,
            &payload,
        )
    };
    for index in 1..=count {
        queue.push(
            &make_pkt(index),
            MIME_TYPE_VP8,
            now.add(index as i64 * interval),
            &mut emit,
        );
    }
    queue.push(
        &make_pkt(0),
        MIME_TYPE_VP8,
        now.add(repair_delay),
        &mut emit,
    );
    assert_eq!(delivered.len(), count + 2);
    assert_eq!(decodable.len(), count + 2);
    for (idx, &seq) in delivered.iter().enumerate() {
        assert_eq!(seq, first.wrapping_add(idx as u16));
    }

    // Pressure cap test (byte bound)
    let mut q2 = VideoReorder::new();
    let mut released = 0usize;
    q2.push(&vp8_delta_pkt(0, 1), MIME_TYPE_VP8, now, |_, _| {
        released += 1
    });
    let big_payload = vec![0u8; 65_000];
    for s in 2..=600u16 {
        let p = pkt(42, s, u32::from(s), false, &big_payload);
        q2.push(&p, MIME_TYPE_VP8, now, |_, _| released += 1);
        assert!(q2.pending_count() <= VIDEO_REORDER_PACKETS);
        assert!(q2.pending_bytes() <= VIDEO_REORDER_BYTES);
    }
    assert!(released > 1);
    q2.flush(now.add(VIDEO_REORDER_WAIT), false, |_, _| released += 1);
    assert_eq!(q2.pending_count(), 0);
    assert_eq!(q2.pending_bytes(), 0);
    assert!(q2.deadline().is_zero());
}

#[test]
fn video_reorder_adaptive_rtt_shortens_only_current_epoch() {
    let now = Time::from_unix(10, 0);
    let mut q = VideoReorder::new();
    let mut out = Vec::new();
    q.push(&vp8_delta_pkt(1, 1), MIME_TYPE_VP8, now, |p, _| {
        out.push(p.header.sequence_number)
    });
    q.push(&vp8_delta_pkt(3, 3), MIME_TYPE_VP8, now, |p, _| {
        out.push(p.header.sequence_number)
    });
    let ep = q.epoch();
    // Stale measurement ignored
    q.apply_repair_wait(
        ep,
        adaptive_video_repair_wait(20 * MILLISECOND),
        now.add(-11 * SECOND),
        now,
    );
    assert_eq!(q.deadline(), now.add(VIDEO_REORDER_WAIT));
    // Wrong epoch ignored
    q.apply_repair_wait(
        ep + 1,
        adaptive_video_repair_wait(20 * MILLISECOND),
        now,
        now,
    );
    assert_eq!(q.deadline(), now.add(VIDEO_REORDER_WAIT));
    // Valid measurement shortens deadline to 250ms
    q.apply_repair_wait(ep, adaptive_video_repair_wait(20 * MILLISECOND), now, now);
    assert_eq!(q.deadline(), now.add(250 * MILLISECOND));
    // Higher RTT later never extends already held packet's deadline
    q.apply_repair_wait(ep, adaptive_video_repair_wait(500 * MILLISECOND), now, now);
    assert_eq!(q.deadline(), now.add(250 * MILLISECOND));
}

#[test]
fn gop_cache_bounds_refill_backfill_and_inject() {
    assert!(gop_cacheable(MIME_TYPE_H264));
    assert!(gop_cacheable(MIME_TYPE_H265));
    assert!(!gop_cacheable(MIME_TYPE_VP8));

    let now = Time::from_unix(1_000, 0);
    let cache = GopCache::new();
    let key_pkts = vec![
        pkt(5, 10, 90, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 1]),
        pkt(5, 11, 90, true, &[0x65, 2]),
    ];
    let delta_pkts = vec![pkt(5, 12, 180, true, &[0x41, 3])];
    cache.observe(MIME_TYPE_H264, key_pkts, true, false, now);
    cache.observe(
        MIME_TYPE_H264,
        delta_pkts,
        false,
        false,
        now.add(16 * MILLISECOND),
    );
    assert_eq!(cache.size().0, 2);

    // Age expiration
    cache.observe(
        MIME_TYPE_H264,
        vec![pkt(5, 13, 270, true, &[0x41, 4])],
        false,
        false,
        now.add(GOP_CACHE_MAX_AGE + MILLISECOND),
    );
    assert_eq!(cache.size(), (0, 0, 0));

    // Packet/byte cap
    cache.observe(
        MIME_TYPE_H264,
        vec![pkt(5, 100, 90, true, &[0x65, 1])],
        true,
        false,
        now,
    );
    for i in 1u16..=9000 {
        let payload = vec![0x41; 1200];
        cache.observe(
            MIME_TYPE_H264,
            vec![pkt(
                5,
                100u16.wrapping_add(i),
                90 + u32::from(i) * 90,
                true,
                &payload,
            )],
            false,
            false,
            now,
        );
        let (_, packets, bytes) = cache.size();
        assert!(packets <= GOP_CACHE_MAX_PACKETS && bytes <= GOP_CACHE_MAX_BYTES);
    }

    // Refill tracker timeout & interval
    let tracker = GopRefillTracker::new();
    assert!(tracker.request_refill(now));
    assert!(tracker.is_pending());
    assert!(tracker.request_refill(now.add(100 * MILLISECOND)));
    assert!(!tracker.request_refill(now.add(GOP_REFILL_TIMEOUT + MILLISECOND)));
    assert!(!tracker.is_pending());
    tracker.mark_refilled(now.add(SECOND));
    assert!(tracker.request_refill(now.add(SECOND + GOP_REFILL_INTERVAL - MILLISECOND)));
    assert!(!tracker.is_pending());

    // inject_gop: drain too slow -> rejected; normal drain -> keyframe admitted, delta backfilled
    let units = vec![
        GopUnit {
            packets: vec![
                pkt(5, 10, 90, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 1]),
                pkt(5, 11, 90, true, &[0x65, 2]),
            ],
            bytes: 40,
            keyframe: true,
        },
        GopUnit {
            packets: vec![pkt(5, 12, 180, true, &[0x41, 3])],
            bytes: 14,
            keyframe: false,
        },
    ];
    let mut cont = VideoContinuity::new();
    let too_slow = inject_gop(
        &mut cont,
        None,
        "pub",
        MIME_TYPE_H264,
        &units,
        now,
        |_| Some(GOP_CACHE_MAX_DRAIN + MILLISECOND),
        |_, _, _| true,
        |_, _, _| {},
    );
    assert!(!too_slow.started && !too_slow.advanced);

    let mut admitted = Vec::new();
    let mut backfill = GopBackfillQueue::new();
    let ok = inject_gop(
        &mut cont,
        None,
        "pub",
        MIME_TYPE_H264,
        &units,
        now,
        |_| Some(100 * MILLISECOND),
        |p, ssrc, ts| {
            admitted.push((p.header.sequence_number, ssrc, ts));
            true
        },
        |p, ssrc, ts| {
            assert!(backfill.push(p, (ssrc, ts)));
        },
    );
    assert!(ok.started && ok.advanced);
    assert_eq!(admitted, vec![(10, 5, 90), (11, 5, 90)]);
    assert_eq!(backfill.len(), 1);
    assert_eq!(backfill.pop().unwrap().packet.header.sequence_number, 12);
    assert_eq!(GOP_BACKFILL_MAX, 2 * GOP_CACHE_MAX_PACKETS);
}

// ============================================================================
// 3. Media Timing & Upstream Timing Diagnostics
// ============================================================================

#[test]
fn media_timing_clock_domain_switch_and_local_stats() {
    let now = Time::from_unix(1_700_000_000, 0);
    let base: u64 = 0xee7d_5ace_cf55_7fff;
    // MinInt64 split identity from Go's TestNTPAddMinimumDuration
    let want = ntp_add(ntp_add(base, i64::MIN + SECOND), -SECOND);
    assert_eq!(ntp_add(base, i64::MIN), want);
    let m = SourceTimingMapping {
        ntp: base,
        rtp: 4_294_960_000,
        clock_rate: 90_000,
        received_at: now,
    };
    assert_eq!(
        m.timestamp_at(m.capture_time(m.rtp.wrapping_add(9000))),
        m.rtp.wrapping_add(9000)
    );
    assert_eq!(
        ntp_duration(m.capture_time(m.rtp.wrapping_add(90_000)), base),
        SECOND
    );

    // Switching from publisher mapping to server-clock fallback after SR ages out
    let table = SourceTimingTable::new();
    table.bind("pub", 1, 1);
    table.observe(
        "pub",
        1,
        &SenderReport {
            ssrc: 1,
            ntp_time: base,
            rtp_time: 1000,
            ..SenderReport::default()
        },
        48_000,
        now,
    );
    let reg = Arc::new(MediaEgressRegistry::new());
    let es = MediaEgressStream::new(reg);
    es.timing().observe_sent(
        &RtpHeader {
            ssrc: 99,
            timestamp: 1000,
            ..RtpHeader::default()
        },
        100,
        "pub",
        1,
        1000,
        0,
        Some(&table),
        now,
    );
    let (sr1, g1) = es
        .timing()
        .build_sender_report(&table, 48_000, now)
        .unwrap();
    assert_eq!(g1, 1);
    assert!(es.timing().commit_report(&sr1, g1, now));
    // Duplicate NTP rejected
    assert!(!es.timing().commit_report(&sr1, g1, now.add(MILLISECOND)));

    // Keep stream active until publisher SR ages out past SOURCE_TIMING_MAX_AGE
    let late = now.add(SOURCE_TIMING_MAX_AGE + SECOND);
    es.timing().observe_sent(
        &RtpHeader {
            ssrc: 99,
            timestamp: 1000 + 16 * 48_000,
            ..RtpHeader::default()
        },
        100,
        "pub",
        1,
        1000 + 16 * 48_000,
        0,
        Some(&table),
        late,
    );
    // Domain transition to server clock triggers generation 2 + holdoff
    assert!(
        es.timing()
            .build_sender_report(&table, 48_000, late)
            .is_none()
    );
    let after_holdoff = late.add(TIMING_GENERATION_HOLDOFF);
    let (sr_fb, g2) = es
        .timing()
        .build_sender_report(&table, 48_000, after_holdoff)
        .unwrap();
    assert_eq!(g2, 2);
    assert_eq!(
        sr_fb.rtp_time,
        server_clock_report(99, 1000 + 16 * 48_000, late, 48_000, 2, 200, after_holdoff).rtp_time
    );

    // LocalSendStats
    let local = LocalSendStats::new();
    assert!(local.report(5, 48_000, now).is_none());
    local.observe(
        &RtpHeader {
            ssrc: 5,
            timestamp: 1000,
            ..RtpHeader::default()
        },
        50,
        now,
    );
    let lsr = local.report(5, 48_000, now.add(SECOND)).unwrap();
    assert_eq!(lsr.rtp_time, 49_000);
    assert_eq!(lsr.packet_count, 1);
    assert_eq!(lsr.octet_count, 50);
    assert_eq!(rtp_ticks(SECOND, 48_000), 48_000);
}

#[test]
fn upstream_timing_session_lifecycle_json_and_expiry() {
    let base = Time::from_unix(1_700_000_000, 0);
    assert_eq!(timing_extension_id(&[(0, TIMING_TRANSPORT_URI)]), 0);
    assert_eq!(timing_extension_id(&[(256, TIMING_TRANSPORT_URI)]), 0);

    let s = UpstreamTimingSession::new(
        StreamTimingRequest {
            route: StreamRouteRequest {
                publisher_id: "pub".to_owned(),
                slot: SLOT_CAM.to_owned(),
                generation: 99,
                ssrc: 42,
                route_token: "abc".to_owned(),
            },
            peer_id: "peer-1".to_owned(),
            ingress_started_at: 12345,
        },
        base,
        true,
    );
    let mut h = RtpHeader {
        version: 2,
        ssrc: 42,
        sequence_number: 1,
        ..RtpHeader::default()
    };
    h.set_extension(3, vec![0x00, 0x05]).unwrap();
    s.record_rtp(&h, 3, base.add(5 * MILLISECOND));
    s.observe_rtp_hook_ns(1234);
    s.observe_rtp_hook_ns(5678);

    let fb = TwccFeedback {
        sender_ssrc: 10,
        media_ssrc: 42,
        base_sequence_number: 5,
        packet_status_count: 2,
        reference_time: 100,
        fb_pkt_count: 1,
        packet_chunks: vec![TwccChunk::RunLength {
            chunk_type: 0,
            packet_status_symbol: 1,
            run_length: 2,
        }],
        recv_deltas: vec![
            Some(TwccRecvDelta {
                kind: 1,
                delta_us: 250,
            }),
            Some(TwccRecvDelta {
                kind: 1,
                delta_us: 500,
            }),
        ],
    };
    assert!(copy_timing_feedback(&fb).is_ok());
    let idxs = s.begin_feedback(&[fb], base.add(10 * MILLISECOND));
    // Unsettled while feedback write is in flight
    let mid = s.snapshot(base.add(15 * MILLISECOND));
    assert!(!mid.settled && !mid.data_available && !mid.complete);
    s.end_feedback(&idxs, 28, true, base.add(12 * MILLISECOND));
    s.begin_read_stage(1, "ordinary", Time::default(), base.add(MILLISECOND));
    s.end_read_stage(
        1,
        "ordinary",
        base.add(MILLISECOND),
        base.add(MILLISECOND + UPSTREAM_READ_STAGE_THRESHOLD + MILLISECOND),
        "packet",
    );
    s.stop("complete", base.add(30 * MILLISECOND));
    let snap = s.snapshot(base.add(40 * MILLISECOND));
    assert!(snap.settled && snap.data_available && snap.complete);
    assert_eq!(snap.rtp_hook_count, 2);
    assert_eq!(snap.rtp_hook_max_ns, 5678);
    assert!(snap.read_stages.as_ref().unwrap().boundary.is_some());

    // JSON round-trip with generation serialized as string
    let encoded = serde_json::to_string(&snap).unwrap();
    assert!(encoded.contains("\"generation\":\"99\""));
    let decoded: StreamTimingDiagnostics = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded.generation, 99);
    assert_eq!(decoded.rtp.len(), 1);

    // Expire releases bulk data
    s.expire();
    let expired = s.snapshot(base.add(50 * MILLISECOND));
    assert_eq!(expired.reason, "expired");
    assert!(expired.rtp.is_empty());

    // Deadline & write error stop
    let s2 = UpstreamTimingSession::new(
        StreamTimingRequest {
            route: StreamRouteRequest {
                ssrc: 42,
                ..StreamRouteRequest::default()
            },
            ..StreamTimingRequest::default()
        },
        base,
        false,
    );
    s2.record_rtp(&h, 3, base.add(UPSTREAM_TIMING_DURATION));
    assert!(s2.is_stopped());
    assert_eq!(
        s2.snapshot(base.add(UPSTREAM_TIMING_DURATION)).reason,
        "complete"
    );
    assert_eq!(UPSTREAM_TIMING_MAX_BYTES, 16 * 1024 * 1024);
}

// ============================================================================
// 4. Media Pacer & Egress
// ============================================================================

#[test]
fn media_pacer_manual_voice_priority_repair_coalescing_rtx_and_busy_requeue() {
    let base = Time::from_unix(2_000, 0);
    let reg = Arc::new(MediaEgressRegistry::new());
    let stream = Arc::new(MediaEgressStream::new(Arc::clone(&reg)));
    stream.set_output_ssrc(11);
    reg.bind("vid-1", Arc::clone(&stream)).unwrap();

    let pacer = MediaPacer::new_manual(base, Some(Arc::clone(&reg)));
    pacer.set_rtx_seed_for_test(500);

    let sent_headers = Arc::new(Mutex::new(Vec::<RtpHeader>::new()));
    let sh = Arc::clone(&sent_headers);
    pacer.add_stream(
        11,
        PacedStreamConfig {
            binding_id: "vid-1".to_owned(),
            twcc_id: 3,
            audio: false,
            rtx_ssrc: 22,
        },
        Arc::new(move |h, p| {
            sh.lock().unwrap().push(h.clone());
            Ok(h.marshal_size() + p.len())
        }),
    );

    let audio_sent = Arc::new(AtomicUsize::new(0));
    let as_clone = Arc::clone(&audio_sent);
    let astream = Arc::new(MediaEgressStream::new(Arc::clone(&reg)));
    astream.set_output_ssrc(33);
    reg.bind("aud-1", Arc::clone(&astream)).unwrap();
    pacer.add_stream(
        33,
        PacedStreamConfig {
            binding_id: "aud-1".to_owned(),
            twcc_id: 0,
            audio: true,
            rtx_ssrc: 0,
        },
        Arc::new(move |h, p| {
            as_clone.fetch_add(1, Ordering::Relaxed);
            Ok(h.marshal_size() + p.len())
        }),
    );

    // Prepare primary video packet with a busy scope gate that flips to ready
    let busy_flag = Arc::new(AtomicBool::new(true));
    let bf = Arc::clone(&busy_flag);
    let ticket = MediaTicket {
        delivery: MediaDelivery {
            sender_id: "pub".to_owned(),
            recipient_id: "sub".to_owned(),
            slot: SLOT_CAM.to_owned(),
            ..MediaDelivery::default()
        },
        scope_check: Some(Arc::new(move |_, mode, commit| {
            if mode == EgressScopeMode::Try && bf.load(Ordering::Relaxed) {
                return true;
            }
            commit();
            false
        })),
        video_source: 11,
        ..MediaTicket::default()
    };
    let prepared_vid = stream
        .prepare(&pkt(11, 1, 90, true, &[0x65; 100]), ticket, base)
        .unwrap();

    // Queue primary + duplicate RTX repairs (second RTX must coalesce!)
    pacer
        .write_at(&prepared_vid.header, &prepared_vid.payload, base)
        .unwrap();
    let mut rtx_hdr = prepared_vid.header.clone();
    rtx_hdr.ssrc = 22;
    let rtx_payload = [0x00u8, 0x01, 0xaa, 0xbb];
    assert!(queued_repair_key(1, false, 22, &rtx_hdr, &rtx_payload).is_active());
    pacer.write_at(&rtx_hdr, &rtx_payload, base).unwrap();
    pacer.write_at(&rtx_hdr, &rtx_payload, base).unwrap();
    assert_eq!(pacer.diagnostic_snapshot(base).coalesced_repairs, 1);

    // Tick while scope is busy -> packet requeued to head, zero drops recorded!
    pacer.tick_video(base.add(10 * MILLISECOND));
    assert!(sent_headers.lock().unwrap().is_empty());
    assert_eq!(
        pacer
            .diagnostic_snapshot(base.add(10 * MILLISECOND))
            .dropped_scope,
        0
    );
    assert_eq!(pacer.queue_stats().0, 2);

    // Unblock scope -> both primary (with TWCC=0) and RTX (with RTX seq=500, TWCC=1) send
    busy_flag.store(false, Ordering::Relaxed);
    pacer.tick_video(base.add(20 * MILLISECOND));
    let sent = sent_headers.lock().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].ssrc, 11);
    assert_eq!(sent[0].get_extension(3), Some(&[0, 0][..]));
    assert_eq!(sent[1].ssrc, 22);
    assert_eq!(sent[1].sequence_number, 500);
    assert_eq!(sent[1].get_extension(3), Some(&[0, 1][..]));
    assert_eq!(pacer.twcc_counters(), (2, 2));
    drop(sent);

    // Voice drains even when video target bitrate is 0
    pacer.set_target_bitrate(0);
    let prepared_aud = astream
        .prepare(
            &pkt(33, 1, 960, false, &[1, 2, 3, 4]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_MIC.to_owned(),
                    ..MediaDelivery::default()
                },
                ..MediaTicket::default()
            },
            base.add(30 * MILLISECOND),
        )
        .unwrap();
    pacer
        .write_at(
            &prepared_aud.header,
            &prepared_aud.payload,
            base.add(30 * MILLISECOND),
        )
        .unwrap();
    assert!(!pacer.drain_audio(base.add(30 * MILLISECOND)));
    assert_eq!(audio_sent.load(Ordering::Relaxed), 1);

    // JSON serialization of VideoPacerDiagnostics
    let diag: VideoPacerDiagnostics = pacer.diagnostic_snapshot(base.add(40 * MILLISECOND));
    let json = serde_json::to_string(&diag).unwrap();
    assert!(json.contains("\"terminal_drops\""));
    assert!(json.contains("\"coalesced_repairs\":1"));

    // Close rejects further writes with ClosedPipe
    pacer.close();
    assert_eq!(
        pacer.write_at(&prepared_vid.header, &prepared_vid.payload, base),
        Err(PacerError::ClosedPipe)
    );
}

#[test]
fn media_pacer_ring_growth_across_wrap_and_live_workers() {
    let base = Time::from_unix(3_000, 0);
    let p = MediaPacer::new_manual(base, None);
    let delivered = Arc::new(Mutex::new(Vec::<u16>::new()));
    let dc = Arc::clone(&delivered);
    p.add_stream(
        1,
        PacedStreamConfig::default(),
        Arc::new(move |h, _| {
            dc.lock().unwrap().push(h.sequence_number);
            Ok(12)
        }),
    );
    p.set_target_bitrate(100_000_000);
    // Push initial capacity, pop half, push again to force wrapped ring growth
    for seq in 0..(MEDIA_PACER_INITIAL_PACKETS as u16) {
        p.write_at(
            &RtpHeader {
                version: 2,
                ssrc: 1,
                sequence_number: seq,
                ..RtpHeader::default()
            },
            &[1],
            base,
        )
        .unwrap();
    }
    p.set_target_bitrate(800_000);
    // Drain some packets, then push past 2x initial capacity
    p.tick_video(base.add(20 * MILLISECOND));
    let drained_first = delivered.lock().unwrap().len();
    assert!(drained_first > 0);
    for seq in (MEDIA_PACER_INITIAL_PACKETS as u16)..(MEDIA_PACER_INITIAL_PACKETS as u16 * 3) {
        p.write_at(
            &RtpHeader {
                version: 2,
                ssrc: 1,
                sequence_number: seq,
                ..RtpHeader::default()
            },
            &[1],
            base.add(20 * MILLISECOND),
        )
        .unwrap();
    }
    p.set_target_bitrate(100_000_000);
    for tick in 1..=20 {
        p.tick_video(base.add(20 * MILLISECOND + tick * 5 * MILLISECOND));
    }
    let got = delivered.lock().unwrap();
    assert_eq!(got.len(), MEDIA_PACER_INITIAL_PACKETS * 3);
    for (i, &seq) in got.iter().enumerate() {
        assert_eq!(seq, i as u16);
    }

    // Live background worker smoke test (voice priority + clean thread join on close)
    let live = MediaPacer::new(None);
    live.set_target_bitrate(0);
    let voice_done = Arc::new(AtomicU32::new(0));
    let vd = Arc::clone(&voice_done);
    live.add_stream(
        2,
        PacedStreamConfig {
            audio: true,
            ..PacedStreamConfig::default()
        },
        Arc::new(move |_, _| {
            vd.fetch_add(1, Ordering::Relaxed);
            Ok(60)
        }),
    );
    live.write(
        &RtpHeader {
            version: 2,
            ssrc: 2,
            ..RtpHeader::default()
        },
        &[1; 48],
    )
    .unwrap();
    for _ in 0..100 {
        if voice_done.load(Ordering::Relaxed) >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(voice_done.load(Ordering::Relaxed), 1);
    live.close();

    // Constants sanity
    assert_eq!(MEDIA_PACER_PACKETS, VIDEO_REORDER_PACKETS);
    assert_eq!(MEDIA_PACER_BYTES, VIDEO_REORDER_BYTES);
    assert_eq!(MEDIA_AUDIO_PACKETS, 256);
    assert_eq!(MEDIA_AUDIO_BYTES, 128 * 1024);
    assert_eq!(MEDIA_RTX_SEQUENCE_STATES, 4096);
    assert_eq!(MEDIA_INPUT_BIN, 100 * MILLISECOND);
    assert_eq!(MEDIA_TICKET_LIFETIME, SECOND);
    assert_eq!(MEDIA_VIDEO_TICKET_LIFETIME, MEDIA_PACER_LIFETIME + SECOND);
    assert_eq!(MEDIA_EGRESS_RETRY_MAX, 2 * SECOND);
}

#[test]
fn media_egress_expiry_policy_guard_and_voice_timeout_exemption() {
    let base = Time::from_unix(4_000, 0);
    let reg = Arc::new(MediaEgressRegistry::new());
    let s = MediaEgressStream::new(Arc::clone(&reg));
    s.set_output_ssrc(10);

    // Guard declined
    let p_guard = s
        .prepare(
            &pkt(10, 1, 90, true, &[1, 2]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_CAM.to_owned(),
                    ..MediaDelivery::default()
                },
                guard: Some(Arc::new(|_, _| {})),
                ..MediaTicket::default()
            },
            base,
        )
        .unwrap();
    let r = s.write_result_kind(
        &p_guard.header,
        &p_guard.payload,
        MediaPacketKind::Primary,
        base,
        |_, _| Ok(10),
    );
    assert_eq!(r.reason, MediaTerminalDropReason::GuardDeclined);

    // Policy revision mismatch & busy
    let p_pol = s
        .prepare(
            &pkt(10, 2, 90, true, &[1, 2]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_CAM.to_owned(),
                    ..MediaDelivery::default()
                },
                video_revision: 5,
                policy_check: Some(Arc::new(|rev| Ok(rev == 6))),
                ..MediaTicket::default()
            },
            base,
        )
        .unwrap();
    let r = s.write_result_kind(
        &p_pol.header,
        &p_pol.payload,
        MediaPacketKind::Primary,
        base,
        |_, _| Ok(10),
    );
    assert_eq!(r.reason, MediaTerminalDropReason::PolicyRevision);

    // Expired ticket (without a denying guard)
    let p_exp = s
        .prepare(
            &pkt(10, 20, 90, true, &[1, 2]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_CAM.to_owned(),
                    ..MediaDelivery::default()
                },
                ..MediaTicket::default()
            },
            base,
        )
        .unwrap();
    let r_exp = s.write_result_kind(
        &p_exp.header,
        &p_exp.payload,
        MediaPacketKind::Primary,
        base.add(MEDIA_VIDEO_TICKET_LIFETIME),
        |_, _| Ok(10),
    );
    assert_eq!(r_exp.reason, MediaTerminalDropReason::ExpiredTicket);

    // Voice timeout/transient buffer error does NOT trigger backoff cooldown
    let p_mic = s
        .prepare(
            &pkt(10, 3, 960, false, &[1, 2]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_MIC.to_owned(),
                    ..MediaDelivery::default()
                },
                ..MediaTicket::default()
            },
            base,
        )
        .unwrap();
    let r_to = s.write_result_kind(
        &p_mic.header,
        &p_mic.payload,
        MediaPacketKind::Primary,
        base,
        |_, _| Err(WriteErrorKind::TransientBuffer),
    );
    assert_eq!(r_to.error, Some(WriteErrorKind::TransientBuffer));
    // Immediately preparing another voice packet still succeeds (no cooldown)
    assert!(
        s.prepare(
            &pkt(10, 4, 1920, false, &[1, 2]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_MIC.to_owned(),
                    ..MediaDelivery::default()
                },
                ..MediaTicket::default()
            },
            base
        )
        .is_some()
    );

    // Video timeout DOES trigger cooldown until base + MEDIA_SOCKET_WRITE_TIMEOUT
    let p_cam = s
        .prepare(
            &pkt(10, 5, 90, true, &[1, 2]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_CAM.to_owned(),
                    ..MediaDelivery::default()
                },
                ..MediaTicket::default()
            },
            base,
        )
        .unwrap();
    let _ = s.write_result_kind(
        &p_cam.header,
        &p_cam.payload,
        MediaPacketKind::Primary,
        base,
        |_, _| Err(WriteErrorKind::Timeout),
    );
    assert!(
        s.prepare(
            &pkt(10, 6, 180, true, &[1, 2]),
            MediaTicket::default(),
            base.add(100 * MILLISECOND)
        )
        .is_none()
    );
    assert!(
        s.prepare(
            &pkt(10, 6, 180, true, &[1, 2]),
            MediaTicket::default(),
            base.add(MEDIA_SOCKET_WRITE_TIMEOUT)
        )
        .is_some()
    );

    // Stage counter rolling snapshot
    let mut stage = VideoStageCounter::default();
    for i in 0..10u32 {
        stage.observe(
            &RtpHeader {
                timestamp: (i + 1) * 3000,
                marker: true,
                ..RtpHeader::default()
            },
            1000,
            true,
            base.add(i64::from(i) * 50 * MILLISECOND),
        );
    }
    let snap = stage.snapshot(base.add(500 * MILLISECOND));
    assert_eq!(snap.packets, 10);
    assert_eq!(snap.frames, 10);
    assert_eq!(snap.markers, 10);
    assert!(!snap.stale);
    assert!(snap.fps.unwrap() > 0.0);
    assert!(snap.bitrate_bps.unwrap() > 0.0);
}

// ============================================================================
// 5. Video Watch State Machine & Startup Sequencing
// ============================================================================

#[test]
fn video_watch_startup_gop_deferral_backoff_and_stuck() {
    let base = Time::from_unix(5_000, 0);
    let mut mgr = VideoWatchManager::new();
    mgr.join_channel(1, "pub");
    mgr.join_channel(1, "sub");
    let pub_gen = mgr.publish_video("pub", SLOT_SCREEN, 0, true).unwrap();
    let sess = mgr.video_watch_session("sub");
    assert!(
        mgr.watch_video("sub", "pub", SLOT_SCREEN, pub_gen, 1, sess, true)
            .unwrap()
    );
    assert!(mgr.watch_startup_pending("sub"));

    let mut sources = HashMap::new();
    sources.insert(
        ("pub".to_owned(), SLOT_SCREEN.to_owned(), String::new()),
        8123,
    );
    let mut writers = HashMap::new();
    writers.insert(
        ("pub".to_owned(), SLOT_SCREEN.to_owned(), String::new()),
        true,
    );
    let mut gop = HashMap::new();
    gop.insert(
        ("pub".to_owned(), SLOT_SCREEN.to_owned(), String::new()),
        true,
    );

    // Managed peer with transport NOT ready -> no request yet
    let not_ready = StartupOutputState {
        managed_egress: true,
        transport_ready: false,
        output_startup_epoch: 0,
        video_sources: sources.clone(),
        has_rtcp_writer: writers.clone(),
        gop_servable: gop.clone(),
    };
    let r0 = mgr.flush_watch_startup("sub", &not_ready, base);
    assert!(r0.requests.is_empty() && r0.retry_ns == 0);

    // Transport ready + GOP servable -> defers for GOP_REFILL_TIMEOUT (500ms)
    let ready_gop = StartupOutputState {
        managed_egress: true,
        transport_ready: true,
        output_startup_epoch: 0,
        video_sources: sources.clone(),
        has_rtcp_writer: writers.clone(),
        gop_servable: gop,
    };
    let r1 = mgr.flush_watch_startup("sub", &ready_gop, base);
    assert!(r1.requests.is_empty());
    assert_eq!(r1.retry_ns, GOP_REFILL_TIMEOUT);

    // After GOP_REFILL_TIMEOUT with no picture, sends upstream keyframe requests
    // with exponential backoff 1s, 2s, 4s, 8s up to WATCH_STARTUP_TRIES (5)
    let ready_no_gop = StartupOutputState {
        managed_egress: true,
        transport_ready: true,
        output_startup_epoch: 0,
        video_sources: sources,
        has_rtcp_writer: writers,
        gop_servable: HashMap::new(),
    };
    let mut t = base.add(GOP_REFILL_TIMEOUT);
    let expected_delays = [
        KEYFRAME_REQUEST_WINDOW,
        2 * KEYFRAME_REQUEST_WINDOW,
        4 * KEYFRAME_REQUEST_WINDOW,
        8 * KEYFRAME_REQUEST_WINDOW,
        0,
    ];
    for (attempt, &want_delay) in expected_delays.iter().enumerate() {
        let state = if attempt == 0 {
            &ready_gop
        } else {
            &ready_no_gop
        };
        let res = mgr.flush_watch_startup("sub", state, t);
        assert_eq!(res.requests.len(), 1, "attempt {attempt}");
        assert_eq!(res.requests[0].ssrc, 8123);
        assert_eq!(res.retry_ns, want_delay, "attempt {attempt}");
        if attempt + 1 < usize::from(WATCH_STARTUP_TRIES) {
            assert!(res.stuck.is_empty());
            assert!(mgr.watch_startup_pending("sub"));
            t = t.add(want_delay);
        } else {
            assert_eq!(res.stuck.len(), 1);
            assert!(!mgr.watch_startup_pending("sub"));
        }
    }
}

#[test]
fn media_pacer_retains_packet_debt_at_low_bitrate_and_rtx_repeat_histogram() {
    let base = Time::from_unix(6_000, 0);
    let p = MediaPacer::new_manual(base, None);
    p.set_target_bitrate(8_000); // 1000 B/s estimate, 1500 B/s burst pacing
    let sent = Arc::new(AtomicUsize::new(0));
    let sc = Arc::clone(&sent);
    p.add_stream(
        1,
        PacedStreamConfig::default(),
        Arc::new(move |_, _| {
            sc.fetch_add(1, Ordering::Relaxed);
            Ok(1200)
        }),
    );
    for seq in 0..20u16 {
        p.write_at(
            &RtpHeader {
                version: 2,
                ssrc: 1,
                sequence_number: seq,
                ..RtpHeader::default()
            },
            &[0u8; 1188],
            base,
        )
        .unwrap();
    }
    for tick in 1..=60 {
        p.tick_video(base.add(tick * 5 * MILLISECOND));
    }
    // 300ms at 8 kbps (1.5x = 1500 B/s -> 450 B credit): at most 1 packet sent
    assert!(sent.load(Ordering::Relaxed) <= 1);

    // RTX repeat repair gap histogram on MediaEgressStream
    let reg = Arc::new(MediaEgressRegistry::new());
    let s = MediaEgressStream::new(reg);
    s.set_output_ssrc(11);
    let prepared = s
        .prepare(
            &pkt(11, 1, 90, true, &[0x65; 100]),
            MediaTicket {
                delivery: MediaDelivery {
                    slot: SLOT_CAM.to_owned(),
                    publication: 1,
                    watch_epoch: 1,
                    ..MediaDelivery::default()
                },
                video_source: 11,
                ..MediaTicket::default()
            },
            base,
        )
        .unwrap();
    // Primary send establishes diagnostic binding
    s.write_result_kind(
        &prepared.header,
        &prepared.payload,
        MediaPacketKind::Primary,
        base,
        |_, _| Ok(112),
    );
    // First RTX repair + two repeat repairs (3ms -> bucket 0, 30ms -> bucket 2)
    let mut rtx_hdr = prepared.header.clone();
    rtx_hdr.ssrc = 22;
    s.write_result_kind(
        &rtx_hdr,
        &prepared.payload,
        MediaPacketKind::Rtx,
        base.add(10 * MILLISECOND),
        |_, _| Ok(114),
    );
    s.write_result_kind(
        &rtx_hdr,
        &prepared.payload,
        MediaPacketKind::Rtx,
        base.add(13 * MILLISECOND),
        |_, _| Ok(114),
    );
    s.write_result_kind(
        &rtx_hdr,
        &prepared.payload,
        MediaPacketKind::Rtx,
        base.add(43 * MILLISECOND),
        |_, _| Ok(114),
    );
    let repairs = s.rtx_repair_snapshot();
    assert_eq!(repairs.first_repairs, 1);
    assert_eq!(repairs.repeat_repairs, 2);
    assert_eq!(repairs.max_repeat_gap_us, 30_000);
    assert_eq!(repairs.repeat_gap_histogram[0], 1);
    assert_eq!(repairs.repeat_gap_histogram[2], 1);
}

#[test]
fn video_watch_policy_guard_detach_and_capture_watch() {
    let mut mgr = VideoWatchManager::new();
    mgr.join_channel(1, "pub");
    mgr.join_channel(1, "a");
    mgr.join_channel(1, "b");
    let pub_gen = mgr
        .publish_video_with_formats("pub", SLOT_SCREEN, 0, true, "", &["vp8", "h264"], 0, 1)
        .unwrap();
    let sa = mgr.video_watch_session("a");
    let sb = mgr.video_watch_session("b");
    mgr.watch_video_with_formats(
        "a",
        "pub",
        SLOT_SCREEN,
        pub_gen,
        1,
        sa,
        true,
        &["vp8", "h264"],
        0,
    )
    .unwrap();
    mgr.watch_video_with_formats(
        "b",
        "pub",
        SLOT_SCREEN,
        pub_gen,
        1,
        sb,
        true,
        &["vp8", "h264"],
        0,
    )
    .unwrap();

    // Capture watch & verify screenaudio shares screen watch consent
    let mut delivery = MediaDelivery {
        sender_id: "pub".to_owned(),
        recipient_id: "a".to_owned(),
        slot: SLOT_SCREEN_AUDIO.to_owned(),
        ..MediaDelivery::default()
    };
    mgr.capture_watch(&mut delivery);
    assert!(mgr.watch_allowed(&delivery));

    // Bounds without E2EE force VP8
    mgr.set_video_policy(
        VideoBounds {
            width: 1280,
            height: 720,
        },
        false,
    );
    assert_eq!(mgr.video_publications("pub")[0].codec, "vp8");
    mgr.set_video_policy(
        VideoBounds {
            width: 1280,
            height: 720,
        },
        true,
    );
    assert_eq!(mgr.video_publications("pub")[0].codec, "h264");

    // Publisher visibility guard hides b from viewer count
    mgr.set_publisher_guard(Some(|access: PublisherAccess| access.subscriber_id != "b"));
    assert_eq!(mgr.video_publications("pub")[0].viewer_count, Some(1));

    // Publication JSON matches Go tags
    let pub_json = serde_json::to_string(&mgr.video_publications("pub")[0]).unwrap();
    assert!(pub_json.contains("\"codec_revision\":\"1\""));
    let parsed: VideoPublication = serde_json::from_str(&pub_json).unwrap();
    assert_eq!(parsed.codec_revision, 1);

    // Detach invalidates receiver session; old session rejected
    mgr.invalidate_client("a");
    let sa2 = mgr.video_watch_session("a");
    assert_ne!(sa2, sa);
    assert_eq!(
        mgr.watch_video("a", "pub", SLOT_SCREEN, pub_gen, 99, sa, true),
        Err(VideoWatchError::WatchStaleOrUnavailable)
    );
    assert!(!mgr.watch_allowed(&delivery));

    // Revoke publication
    mgr.revoke_video("pub", SLOT_SCREEN);
    assert!(mgr.video_publications("pub").is_empty());

    // Sanity check rtp_sequence_delta & AudioContinuity
    assert_eq!(rtp_sequence_delta(0, 65535), 1);
    let mut ac = AudioContinuity::new();
    let now = Time::from_unix(1, 0);
    assert!(
        ac.translate(&pkt(1, 1, 0, false, &[1]), 1, 0, now, 0, false)
            .is_none()
    );
}
