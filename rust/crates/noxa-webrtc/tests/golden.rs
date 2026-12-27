//! Repeats every line of `rust/golden/webrtc/golden.txt`, which the Go
//! original printed via `rust/golden/webrtc/gen.go`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use noxa_cc::{PacketStatusChunk, TransportLayerCc};
use noxa_webrtc::{
    AudioContinuity, AudioIngressDiagnostic, ChannelAudio, EchoScope, GOP_CACHE_LIVENESS, GopCache,
    GopUnit, H264_FORWARD_IDLE_WAIT, H264BoundsInspector, H264ForwardFrame, H265ForwardFrame,
    IceCandidatePairSample, KeyframeRequestOutcome, KeyframeRequestReason,
    MAX_REMOTE_ICE_CANDIDATES, MAX_REMOTE_MEDIA_SECTIONS, MAX_REMOTE_RIDS,
    MAX_REMOTE_SSRC_ATTRIBUTES, MEDIA_INPUT_BIN, MEDIA_OPUS_PAYLOAD_TYPE, MILLISECOND,
    MIME_TYPE_H264, MIME_TYPE_H265, MIME_TYPE_RTX, MIME_TYPE_VP8, MediaDelivery,
    MediaEgressRegistry, MediaEgressStream, MediaPacer, MediaPacketKind, MediaTicket,
    PacedStreamConfig, PeerError, ReceptionReport, RemoteIcePolicy, RepairNackFilter, RtcpGoodbye,
    RtpCodecCapability, RtpHeader, RtpPacket, SECOND, SLOT_CAM, SLOT_MIC, SLOT_SCREEN,
    SLOT_SCREEN_AUDIO, SelectedStreamRoute, SenderReport, SourceTimingTable, StreamRouteRequest,
    StreamTimingRequest, TIMING_GENERATION_HOLDOFF, TIMING_TRANSPORT_URI, Time, TwccChunk,
    TwccFeedback, TwccRecvDelta, UpstreamTimingSession, Vad, VideoBounds, VideoContinuity,
    VideoIngressDiagnostic, VideoLimitsState, VideoReorder, VideoWatchError, VideoWatchManager,
    Vp8BoundsInspector, WhisperConfig, WhisperScopeTable, adaptive_video_repair_wait,
    admitted_h264_codec, admitted_h265_level, audio_level, bounded_transport_feedback,
    check_native_offer, check_remote_sdp_budget, copy_timing_feedback, description_candidates,
    evaluate_stream_route, h265_unit_vcl_type, inject_gop, is_default_slot, is_voice_rtp,
    layer_fallback, native_peer_id, ntp_add, ntp_duration, observe_repair_receipt,
    offer_restarts_ice, parse_h264_pps, parse_h264_sps, preflight_h264_sps,
    published_video_sections, queued_repair_key, remote_fingerprint, repair_format_payload,
    rewrite_opus_fmtp, rtp_sequence_delta, rtp_ticks, sanitize_offer, server_ntp, slot_diff,
    slot_stream_id, slot_track_id, stabilize_offer_extensions, timing_extension_id,
    unannounced_outputs, usable_ice_interface, valid_h264_temporal_prefix,
    validate_stream_route_candidate, validate_video_limits, video_format_capabilities,
    video_repair_rtt_from_stats, voice_server_track_from_report, watch_slot,
};
use noxa_webrtc_nackgen::{NackPair, TransportLayerNack};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/webrtc/golden.txt"
);

fn mk_pkt(ssrc: u32, seq: u16, ts: u32, marker: bool, payload: &[u8]) -> RtpPacket {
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

fn mk_pad(ssrc: u32, seq: u16, ts: u32) -> RtpPacket {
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
        let len = n.len() as u16;
        b.extend_from_slice(&len.to_be_bytes());
        b.extend_from_slice(n);
    }
    b
}

#[allow(clippy::too_many_arguments)]
fn vp8_key(ssrc: u32, seq: u16, ts: u32, w: u16, h: u16, pic: u16, tl0: u8, key: u8) -> RtpPacket {
    let p = vec![
        0x90,
        0xe0,
        0x80 | ((pic >> 8) as u8),
        pic as u8,
        tl0,
        key & 0x1f,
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
    mk_pkt(ssrc, seq, ts, true, &p)
}

fn vp8_delta(ssrc: u32, seq: u16, ts: u32, pic: u16, tl0: u8, key: u8) -> RtpPacket {
    let p = vec![
        0x90,
        0xe0,
        0x80 | ((pic >> 8) as u8),
        pic as u8,
        tl0,
        key & 0x1f,
        0x11,
        0x00,
        0x00,
        0x01,
    ];
    mk_pkt(ssrc, seq, ts, true, &p)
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

fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn fmt_go_slice<T: std::fmt::Display>(items: &[T]) -> String {
    let parts: Vec<String> = items.iter().map(ToString::to_string).collect();
    format!("[{}]", parts.join(" "))
}

fn run_rust_golden() -> Vec<String> {
    let mut out = Vec::new();
    let base = Time::from_unix(1_700_000_000, 0);

    // 1. rtpSequenceDelta
    for (a, b) in [
        (0u16, 0u16),
        (1, 0),
        (0, 1),
        (0, 65535),
        (65535, 0),
        (32767, 0),
        (32768, 0),
        (100, 65500),
        (65500, 100),
    ] {
        out.push(format!("seq_delta\t{a}\t{b}\t{}", rtp_sequence_delta(a, b)));
    }

    // 2. Codec admission & capability masks
    let h264_cases = [
        (
            MIME_TYPE_H264,
            90_000,
            "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42001f",
        ),
        (
            "video/h264",
            90_000,
            "PACKETIZATION-MODE=1;PROFILE-LEVEL-ID=42002A",
        ),
        (
            MIME_TYPE_H264,
            90_000,
            "packetization-mode=0;profile-level-id=42001f",
        ),
        (
            MIME_TYPE_H264,
            90_000,
            "packetization-mode=1;profile-level-id=42e01f",
        ),
        (
            MIME_TYPE_H264,
            90_000,
            "packetization-mode=1;packetization-mode=1;profile-level-id=42001f",
        ),
        (
            MIME_TYPE_H264,
            48_000,
            "packetization-mode=1;profile-level-id=42001f",
        ),
        (
            MIME_TYPE_VP8,
            90_000,
            "packetization-mode=1;profile-level-id=42001f",
        ),
    ];
    for (i, (mime, rate, fmtp)) in h264_cases.iter().enumerate() {
        let cap = RtpCodecCapability {
            mime_type: (*mime).to_owned(),
            clock_rate: *rate,
            sdp_fmtp_line: (*fmtp).to_owned(),
            ..RtpCodecCapability::default()
        };
        out.push(format!("admit_h264\t{i}\t{}", admitted_h264_codec(&cap)));
    }

    let h265_cases = [
        (
            MIME_TYPE_H265,
            90_000,
            "profile-id=1;tier-flag=0;level-id=120;tx-mode=SRST;sprop-max-don-diff=0;interop-constraints=B00000000000",
        ),
        ("video/h265", 90_000, "level-id=93"),
        (MIME_TYPE_H265, 90_000, "profile-id=2;level-id=120"),
        (MIME_TYPE_H265, 90_000, "tier-flag=1;level-id=120"),
        (MIME_TYPE_H265, 90_000, "tx-mode=MRST;level-id=120"),
        (MIME_TYPE_H265, 90_000, "sprop-max-don-diff=1;level-id=120"),
        (MIME_TYPE_H265, 90_000, "level-id=99"),
        (MIME_TYPE_H265, 90_000, "profile-id=1;tier-flag=0"),
        (MIME_TYPE_H265, 90_000, "level-id=120;level-id=120"),
    ];
    for (i, (mime, rate, fmtp)) in h265_cases.iter().enumerate() {
        let cap = RtpCodecCapability {
            mime_type: (*mime).to_owned(),
            clock_rate: *rate,
            sdp_fmtp_line: (*fmtp).to_owned(),
            ..RtpCodecCapability::default()
        };
        let (lvl, ok) = match admitted_h265_level(&cap) {
            Some(l) => (l, true),
            None => (0, false),
        };
        out.push(format!("admit_h265\t{i}\t{lvl}\t{ok}"));
    }

    let rtx_cases = [
        (90_000, "apt=96"),
        (90_000, "apt=127"),
        (90_000, "apt=128"),
        (90_000, "apt=96;apt=96"),
        (48_000, "apt=96"),
    ];
    for (i, (rate, fmtp)) in rtx_cases.iter().enumerate() {
        let cap = RtpCodecCapability {
            mime_type: MIME_TYPE_RTX.to_owned(),
            clock_rate: *rate,
            sdp_fmtp_line: (*fmtp).to_owned(),
            ..RtpCodecCapability::default()
        };
        let (apt, ok) = match repair_format_payload(&cap) {
            Some(a) => (a, true),
            None => (0, false),
        };
        out.push(format!("rtx_apt\t{i}\t{apt}\t{ok}"));
    }

    let fmt_cases: [(&[&str], u8); 10] = [
        (&[], 0),
        (&["vp8"], 0),
        (&["vp8", "h264"], 0),
        (&["vp8", "h264", "h265"], 120),
        (&["vp8", "h265"], 93),
        (&["vp8", "h265"], 0),
        (&["vp8", "h264"], 120),
        (&["h264"], 0),
        (&["vp8", "vp8"], 0),
        (&["vp8", "av1"], 0),
    ];
    for (i, (codecs, level)) in fmt_cases.iter().enumerate() {
        let (mask, ok) = match video_format_capabilities(codecs, *level) {
            Some(m) => (m, true),
            None => (0, false),
        };
        out.push(format!("fmt_caps\t{i}\t{mask}\t{ok}"));
    }

    // 3. H.264 forwarding
    {
        let reasons: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let rclone = Arc::clone(&reasons);
        let mut f = H264ForwardFrame::new(false).with_on_reject(move |r, m| {
            rclone.lock().unwrap().push(format!("{}:{}", r as u8, m));
        });
        let steps: Vec<(RtpPacket, i64)> = vec![
            (
                mk_pkt(7, 1, 90, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 2]),
                0,
            ),
            (mk_pkt(7, 2, 90, false, &[0x7c, 0x85, 3]), 10 * MILLISECOND),
            (mk_pad(7, 3, 0), 20 * MILLISECOND),
            (mk_pkt(7, 4, 90, true, &[0x7c, 0x45, 4]), 30 * MILLISECOND),
            (mk_pkt(7, 6, 180, true, &[0x41, 9]), 40 * MILLISECOND),
            (mk_pkt(7, 7, 270, false, &[0x7c, 0x81, 5]), 50 * MILLISECOND),
            (mk_pkt(8, 9, 360, true, &[0x41, 6]), 60 * MILLISECOND),
            (mk_pkt(8, 10, 450, false, &[0x81, 1]), 70 * MILLISECOND),
            (mk_pkt(8, 11, 450, true, &[0x65, 1]), 80 * MILLISECOND),
            (
                mk_pkt(8, 12, 540, false, &[0x7c, 0x81, 1]),
                90 * MILLISECOND,
            ),
            (
                mk_pkt(8, 13, 540, true, &[0x7c, 0x41, 2]),
                90 * MILLISECOND + H264_FORWARD_IDLE_WAIT + MILLISECOND,
            ),
            (mk_pkt(8, 14, 630, false, &[0x7c, 0xa1]), 4 * SECOND),
            (
                mk_pkt(8, 15, 630, true, &[0x7c, 0x61]),
                4 * SECOND + MILLISECOND,
            ),
        ];
        for (i, (pkt, dt)) in steps.iter().enumerate() {
            let res = f.push(pkt, base.add(*dt));
            out.push(format!(
                "h264_fwd\t{i}\t{}\t{}\t{}",
                res.packets.len(),
                res.keyframe,
                res.lost
            ));
        }
        out.push(format!(
            "h264_fwd_rejects\t{}",
            reasons.lock().unwrap().join(",")
        ));
    }

    // 4. H.265 forwarding + RASL/RADL continuity
    {
        let mut f = H265ForwardFrame::new();
        let steps: Vec<(RtpPacket, i64)> = vec![
            (mk_pkt(7, 1, 90, true, &hevc_nal(32, false)), 0),
            (mk_pkt(7, 2, 180, true, &hevc_nal(33, false)), MILLISECOND),
            (
                mk_pkt(7, 3, 270, true, &hevc_nal(34, false)),
                2 * MILLISECOND,
            ),
            (
                mk_pkt(7, 4, 360, true, &hevc_nal(19, true)),
                3 * MILLISECOND,
            ),
            (
                mk_pkt(7, 5, 450, false, &[98, 1, 0x81, 0x80]),
                4 * MILLISECOND,
            ),
            (mk_pad(7, 6, 0), 5 * MILLISECOND),
            (mk_pkt(7, 7, 450, true, &[98, 1, 0x41, 1]), 6 * MILLISECOND),
            (mk_pkt(7, 8, 540, true, &[98, 1, 0x93]), 7 * MILLISECOND),
            (
                mk_pkt(7, 9, 540, true, &hevc_nal(19, true)),
                8 * MILLISECOND,
            ),
            (
                mk_pkt(
                    7,
                    10,
                    630,
                    true,
                    &hevc_ap(&[
                        hevc_nal(32, false),
                        hevc_nal(33, false),
                        hevc_nal(34, false),
                        hevc_nal(21, true),
                    ]),
                ),
                9 * MILLISECOND,
            ),
        ];
        let mut cra_unit = Vec::new();
        for (i, (pkt, dt)) in steps.iter().enumerate() {
            let res = f.push(pkt, base.add(*dt));
            let (vcl, has_vcl) = match h265_unit_vcl_type(&res.packets) {
                Some(v) => (v, true),
                None => (0, false),
            };
            out.push(format!(
                "h265_fwd\t{i}\t{}\t{}\t{}\t{vcl}\t{has_vcl}",
                res.packets.len(),
                res.keyframe,
                res.lost
            ));
            if i == steps.len() - 1 {
                cra_unit = res.packets;
            }
        }
        let mut fresh = VideoContinuity::new();
        let rasl = vec![mk_pkt(7, 11, 720, true, &hevc_nal(9, true))];
        let radl = vec![mk_pkt(7, 12, 810, true, &hevc_nal(7, true))];
        let trail = vec![mk_pkt(7, 13, 900, true, &hevc_nal(1, true))];
        let ok_cra = fresh.begin_h265_frame(&cra_unit, true);
        let out_cra = fresh.translate_h265(&cra_unit[0], base, true);
        let ok_rasl = fresh.begin_h265_frame(&rasl, false);
        let ok_radl = fresh.begin_h265_frame(&radl, false);
        let out_radl = fresh.translate_h265(&radl[0], base.add(10 * MILLISECOND), false);
        let ok_trail = fresh.begin_h265_frame(&trail, false);
        let out_trail = fresh.translate_h265(&trail[0], base.add(20 * MILLISECOND), false);
        out.push(format!(
            "h265_cont\t{ok_cra}\t{}:{}\t{ok_rasl}\t{ok_radl}:{}:{}\t{ok_trail}:{}:{}",
            out_cra.is_some(),
            out_cra.as_ref().unwrap().header.sequence_number,
            out_radl.is_some(),
            out_radl.as_ref().unwrap().header.sequence_number,
            out_trail.is_some(),
            out_trail.as_ref().unwrap().header.sequence_number
        ));
    }

    // 5. VP8 bounds & continuity + Audio continuity
    {
        let mut insp = Vp8BoundsInspector::new(VideoBounds {
            width: 1280,
            height: 720,
        });
        let pkts = [
            vp8_key(1, 1, 90, 640, 360, 10, 1, 1),
            vp8_delta(1, 2, 180, 11, 1, 1),
            vp8_key(1, 3, 270, 1920, 1080, 12, 2, 2),
            vp8_delta(1, 4, 360, 13, 2, 2),
            vp8_key(1, 5, 450, 1280, 720, 14, 3, 3),
        ];
        for (i, p) in pkts.iter().enumerate() {
            out.push(format!("vp8_bounds\t{i}\t{}", insp.accept(p)));
        }
    }
    {
        let mut vc = VideoContinuity::new();
        let p1 = vc.translate(&vp8_key(1, 100, 1000, 640, 360, 50, 5, 3), base);
        let p2 = vc.translate(
            &vp8_delta(1, 101, 4000, 51, 5, 3),
            base.add(33 * MILLISECOND),
        );
        let p3 = vc.translate(
            &vp8_delta(2, 500, 9000, 10, 1, 1),
            base.add(66 * MILLISECOND),
        );
        let p4 = vc.translate(
            &vp8_key(2, 501, 12000, 640, 360, 11, 1, 1),
            base.add(100 * MILLISECOND),
        );
        let p1u = p1.as_ref().unwrap();
        let p2u = p2.as_ref().unwrap();
        let p4u = p4.as_ref().unwrap();
        out.push(format!(
            "vp8_cont\t{}:{}:{}\t{}:{}:{}\t{}\t{}:{}:{}:{}",
            p1.is_some(),
            p1u.header.sequence_number,
            p1u.header.timestamp,
            p2.is_some(),
            p2u.header.sequence_number,
            p2u.header.timestamp,
            p3.is_some(),
            p4.is_some(),
            p4u.header.sequence_number,
            p4u.header.timestamp,
            hex_lower(&p4u.payload[..6])
        ));
    }
    {
        let mut ac = AudioContinuity::new();
        let a1 = ac.translate(
            &mk_pkt(10, 50, 4800, false, &[1, 2, 3]),
            1,
            48000,
            base,
            0,
            false,
        );
        let a2 = ac.translate(
            &mk_pkt(11, 51, 5760, false, &[1, 2, 3]),
            1,
            48000,
            base.add(20 * MILLISECOND),
            0,
            false,
        );
        let a3 = ac.translate(
            &mk_pkt(11, 900, 1000, false, &[1, 2, 3]),
            2,
            48000,
            base.add(40 * MILLISECOND),
            5760,
            true,
        );
        out.push(format!(
            "audio_cont\t{}:{}:{}\t{}\t{}:{}:{}",
            a1.is_some(),
            a1.as_ref().unwrap().header.sequence_number,
            a1.as_ref().unwrap().header.timestamp,
            a2.is_some(),
            a3.is_some(),
            a3.as_ref().unwrap().header.sequence_number,
            a3.as_ref().unwrap().header.timestamp,
        ));
    }

    // 5b. H.264 bounds inspector (Baseline 640x360 SPS/PPS + encrypted prefix)
    {
        let sps_bits = format!(
            "{}{}{}{}{}{}{}{}{}{}{}{}{}{}",
            ue_bits(0),
            ue_bits(0),
            ue_bits(2),
            ue_bits(1),
            "0",
            ue_bits(39),
            ue_bits(22),
            "11",
            "1",
            ue_bits(0),
            ue_bits(0),
            ue_bits(0),
            ue_bits(4),
            "0"
        );
        let mut sps640 = vec![0x67, 66, 0xe0, 31];
        sps640.extend_from_slice(&pack_bits(&sps_bits));
        let pps0 = [0x68, 0xce, 0x3c, 0x80];
        out.push(format!(
            "h264_sps_preflight\t{}",
            preflight_h264_sps(&sps640)
        ));
        let sps_res = parse_h264_sps(
            &sps640,
            VideoBounds {
                width: 1280,
                height: 720,
            },
        );
        let pps_res = parse_h264_pps(&pps0);
        let sps_over = parse_h264_sps(
            &sps640,
            VideoBounds {
                width: 320,
                height: 240,
            },
        );
        let (s_ok, s_id, s_w, s_h) = match sps_res {
            Ok((id, v)) => (true, id, v.width, v.height),
            Err(_) => (false, 0, 0, 0),
        };
        let (p_ok, p_id, p_sps, p_qp) = match pps_res {
            Ok((id, v)) => (true, id, v.sps, v.initial_qp),
            Err(_) => (false, 0, 0, 0),
        };
        out.push(format!(
            "h264_params\t{s_ok}:{s_id}:{s_w}:{s_h}\t{p_ok}:{p_id}:{p_sps}:{p_qp}\t{}",
            sps_over.is_err()
        ));
        out.push(format!(
            "h264_prefix\t{}\t{}",
            valid_h264_temporal_prefix(&[0x0e, 0xc0, 0x80, 0x03, 0x00]),
            valid_h264_temporal_prefix(&[0x0e, 0x40, 0x80, 0x03, 0x00]),
        ));

        // H.264 bounds inspector: STAP-A + FU-A IDR + P-slice + out-of-bounds + encrypted push
        let idr_bits = format!(
            "{}{}{}{}{}{}{}{}{}",
            ue_bits(0),
            ue_bits(2),
            ue_bits(0),
            "0000",
            ue_bits(0),
            "00",
            ue_bits(0),
            ue_bits(1),
            "10101010"
        );
        let mut idr_nal = vec![0x65];
        idr_nal.extend_from_slice(&pack_bits(&idr_bits));
        let p_bits = format!(
            "{}{}{}{}{}{}{}{}{}",
            ue_bits(0),
            ue_bits(0),
            ue_bits(0),
            "0001",
            "00",
            "0",
            ue_bits(0),
            ue_bits(1),
            "10101010"
        );
        let mut p_nal = vec![0x41];
        p_nal.extend_from_slice(&pack_bits(&p_bits));
        let mut stap = vec![24u8, (sps640.len() >> 8) as u8, sps640.len() as u8];
        stap.extend_from_slice(&sps640);
        stap.extend_from_slice(&[(pps0.len() >> 8) as u8, pps0.len() as u8]);
        stap.extend_from_slice(&pps0);
        let mid = idr_nal.len() / 2;
        let mut fua1 = vec![0x7c, 0x85];
        fua1.extend_from_slice(&idr_nal[1..mid]);
        let mut fua2 = vec![0x7c, 0x45];
        fua2.extend_from_slice(&idr_nal[mid..]);
        let sps1080_bits = format!(
            "{}{}{}{}{}{}{}{}{}{}{}{}{}{}",
            ue_bits(0),
            ue_bits(0),
            ue_bits(2),
            ue_bits(1),
            "0",
            ue_bits(119),
            ue_bits(67),
            "11",
            "1",
            ue_bits(0),
            ue_bits(0),
            ue_bits(0),
            ue_bits(4),
            "0"
        );
        let mut sps1080 = vec![0x67, 66, 0xe0, 40];
        sps1080.extend_from_slice(&pack_bits(&sps1080_bits));

        let mut clear_insp = H264BoundsInspector::new(
            VideoBounds {
                width: 1280,
                height: 720,
            },
            false,
        );
        let clear_steps = [
            mk_pkt(1, 1, 90, false, &stap),
            mk_pkt(1, 2, 90, false, &fua1),
            mk_pkt(1, 3, 90, true, &fua2),
            mk_pkt(1, 4, 180, true, &p_nal),
            mk_pkt(1, 5, 270, true, &sps1080),
        ];
        for (i, pkt) in clear_steps.iter().enumerate() {
            match clear_insp.push(Some(pkt), base.add(i as i64 * MILLISECOND)) {
                Err(_) => out.push(format!("h264_bounds_clear\t{i}\terr")),
                Ok(None) => out.push(format!("h264_bounds_clear\t{i}\tnone")),
                Ok(Some(au)) => out.push(format!(
                    "h264_bounds_clear\t{i}\tunit:{}:{}:{}:{}",
                    au.packets.len(),
                    au.keyframe,
                    au.width,
                    au.height
                )),
            }
        }

        let mut enc_insp = H264BoundsInspector::new(
            VideoBounds {
                width: 1280,
                height: 720,
            },
            true,
        );
        let mut cipher_idr = vec![0x65u8; 40];
        cipher_idr[38] = 12;
        cipher_idr[39] = 0;
        let enc_steps = [
            mk_pkt(1, 1, 90, false, &sps640),
            mk_pkt(1, 2, 90, false, &pps0),
            mk_pkt(1, 3, 90, false, &[0x0e, 0xc0, 0x80, 0x03, 0x00]),
            mk_pkt(1, 4, 90, true, &cipher_idr),
        ];
        for (i, pkt) in enc_steps.iter().enumerate() {
            match enc_insp.push(Some(pkt), base.add(i as i64 * MILLISECOND)) {
                Err(_) => out.push(format!("h264_bounds_enc\t{i}\terr")),
                Ok(None) => out.push(format!("h264_bounds_enc\t{i}\tnone")),
                Ok(Some(au)) => out.push(format!(
                    "h264_bounds_enc\t{i}\tunit:{}:{}:{}:{}",
                    au.packets.len(),
                    au.keyframe,
                    au.width,
                    au.height
                )),
            }
        }
    }

    // 6. Video reorder buffer & adaptive wait
    for rtt in [
        -1,
        0,
        MILLISECOND,
        25 * MILLISECOND,
        26 * MILLISECOND,
        100 * MILLISECOND,
        500 * MILLISECOND,
        1150 * MILLISECOND,
        2 * SECOND,
    ] {
        out.push(format!(
            "adaptive_wait\t{rtt}\t{}",
            adaptive_video_repair_wait(rtt)
        ));
    }
    {
        let mut q = VideoReorder::new();
        let mut seqs: Vec<String> = Vec::new();
        q.push(
            &mk_pkt(1, 65534, 1, false, &[1, 2]),
            MIME_TYPE_VP8,
            base,
            |p, _| {
                seqs.push(p.header.sequence_number.to_string());
            },
        );
        q.push(
            &mk_pkt(1, 0, 3, false, &[1, 2]),
            MIME_TYPE_VP8,
            base,
            |p, _| {
                seqs.push(p.header.sequence_number.to_string());
            },
        );
        q.push(
            &mk_pkt(1, 2, 5, false, &[1, 2]),
            MIME_TYPE_VP8,
            base.add(50 * MILLISECOND),
            |p, _| seqs.push(p.header.sequence_number.to_string()),
        );
        let d1 = q.deadline().sub(base);
        let ep = q.epoch();
        q.apply_repair_wait(
            ep,
            adaptive_video_repair_wait(50 * MILLISECOND),
            base.add(60 * MILLISECOND),
            base.add(70 * MILLISECOND),
        );
        let d2 = q.deadline().sub(base);
        q.push(
            &mk_pkt(1, 65535, 2, false, &[1, 2]),
            MIME_TYPE_VP8,
            base.add(80 * MILLISECOND),
            |p, _| seqs.push(p.header.sequence_number.to_string()),
        );
        let d3 = q.deadline().sub(base);
        q.flush(base.add(349 * MILLISECOND), false, |p, _| {
            seqs.push(p.header.sequence_number.to_string());
        });
        let n_before = seqs.len();
        q.flush(base.add(350 * MILLISECOND), false, |p, _| {
            seqs.push(p.header.sequence_number.to_string());
        });
        out.push(format!(
            "reorder\t{d1}\t{d2}\t{d3}\t{n_before}\t{}\t{}",
            seqs.join(","),
            q.pending_count()
        ));
    }

    // 7. GOP cache
    {
        let c = GopCache::new();
        let k = vec![
            mk_pkt(5, 65535, 90, false, &[0x67, 1]),
            mk_pkt(5, 0, 90, true, &[0x65, 2]),
        ];
        let d = vec![mk_pkt(5, 1, 180, true, &[0x41, 3])];
        let next = mk_pkt(5, 2, 270, true, &[0x41, 4]);
        c.observe(MIME_TYPE_H264, k, true, false, base);
        c.observe(MIME_TYPE_H264, d, false, false, base.add(16 * MILLISECOND));
        let (u, pk, by) = c.size();
        let snap_ok = c
            .snapshot_before(base.add(32 * MILLISECOND), &next, MIME_TYPE_H264)
            .map_or(0, |v| v.len());
        let snap_bad_seq = c
            .snapshot_before(
                base.add(32 * MILLISECOND),
                &mk_pkt(5, 3, 270, true, &[0x41, 4]),
                MIME_TYPE_H264,
            )
            .map_or(0, |v| v.len());
        let snap_bad_mime = c
            .snapshot_before(base.add(32 * MILLISECOND), &next, MIME_TYPE_H265)
            .map_or(0, |v| v.len());
        let stale = c.servable(
            base.add(16 * MILLISECOND + GOP_CACHE_LIVENESS + MILLISECOND),
            MIME_TYPE_H264,
        );
        c.observe(
            MIME_TYPE_H264,
            vec![next],
            false,
            true,
            base.add(32 * MILLISECOND),
        );
        let after_lost = c.servable(base.add(32 * MILLISECOND), MIME_TYPE_H264);
        out.push(format!(
            "gop_cache\t{u}:{pk}:{by}\t{snap_ok}\t{snap_bad_seq}\t{snap_bad_mime}\t{stale}\t{after_lost}"
        ));

        // inject_gop scenarios
        let h264_units = vec![
            GopUnit {
                packets: vec![
                    mk_pkt(5, 10, 90, false, &[24, 0, 2, 0x67, 1, 0, 2, 0x68, 1]),
                    mk_pkt(5, 11, 90, true, &[0x65, 2]),
                ],
                bytes: 40,
                keyframe: true,
            },
            GopUnit {
                packets: vec![mk_pkt(5, 12, 180, true, &[0x41, 3])],
                bytes: 14,
                keyframe: false,
            },
        ];
        // 0: drain exceeds GOP_CACHE_MAX_DRAIN
        let p_slow = MediaPacer::new_manual(base, None);
        p_slow.set_target_bitrate(100);
        let mut c0 = VideoContinuity::new();
        let mut bf0 = Vec::new();
        let r0 = inject_gop(
            &mut c0,
            None,
            "pub",
            MIME_TYPE_H264,
            &h264_units,
            base,
            |b| Some(p_slow.video_drain(b)),
            |_, _, _| true,
            |p, _, _| bf0.push(p),
        );
        out.push(format!(
            "inject_gop\t0\t{}:{}\t{}\t{}",
            r0.started,
            r0.advanced,
            bf0.len(),
            c0.sequence
        ));
        // 1: H.264 fresh viewer
        let p_fast = MediaPacer::new_manual(base, None);
        p_fast.set_target_bitrate(8_000_000);
        let mut c1 = VideoContinuity::new();
        let mut bf1 = Vec::new();
        let r1 = inject_gop(
            &mut c1,
            None,
            "pub",
            MIME_TYPE_H264,
            &h264_units,
            base,
            |b| Some(p_fast.video_drain(b)),
            |_, _, _| true,
            |p, _, _| bf1.push(p),
        );
        out.push(format!(
            "inject_gop\t1\t{}:{}\t{}:{}\t{}",
            r1.started,
            r1.advanced,
            bf1.len(),
            bf1[0].header.sequence_number,
            c1.sequence
        ));
        // 2: H.265 refill dropping RASL and keeping RADL
        let mut c2 = VideoContinuity {
            seen: true,
            ssrc: 7,
            sequence: 9,
            timestamp: 900,
            ..VideoContinuity::default()
        };
        let hevc_units = vec![
            GopUnit {
                packets: vec![mk_pkt(
                    7,
                    10,
                    900,
                    true,
                    &hevc_ap(&[
                        hevc_nal(32, false),
                        hevc_nal(33, false),
                        hevc_nal(34, false),
                        hevc_nal(21, true),
                    ]),
                )],
                bytes: 40,
                keyframe: true,
            },
            GopUnit {
                packets: vec![mk_pkt(7, 11, 990, true, &hevc_nal(9, true))],
                bytes: 15,
                keyframe: false,
            },
            GopUnit {
                packets: vec![mk_pkt(7, 12, 1080, true, &hevc_nal(7, true))],
                bytes: 15,
                keyframe: false,
            },
        ];
        let mut bf2 = Vec::new();
        let r2 = inject_gop(
            &mut c2,
            None,
            "pub",
            MIME_TYPE_H265,
            &hevc_units,
            base,
            |b| Some(p_fast.video_drain(b)),
            |_, _, _| true,
            |p, _, _| bf2.push(p),
        );
        out.push(format!(
            "inject_gop\t2\t{}:{}\t{}:{}\t{}",
            r2.started,
            r2.advanced,
            bf2.len(),
            bf2[0].header.sequence_number,
            c2.sequence
        ));
        // 3: Partial keyframe admission failure
        let mut c3 = VideoContinuity::new();
        let mut admit_count = 0usize;
        let r3 = inject_gop(
            &mut c3,
            None,
            "pub",
            MIME_TYPE_H264,
            &h264_units,
            base,
            |b| Some(p_fast.video_drain(b)),
            |_, _, _| {
                admit_count += 1;
                admit_count == 1
            },
            |_, _, _| {},
        );
        out.push(format!(
            "inject_gop\t3\t{}:{}\t{}\t{}",
            r3.started, r3.advanced, c3.pending_epoch, c3.sequence
        ));
    }

    // 8. Media timing
    let ntp_base: u64 = 0xee7d_5ace_cf55_7fff;
    for d in [
        0i64,
        MILLISECOND,
        -MILLISECOND,
        1500 * MILLISECOND,
        -90 * SECOND,
        i64::MIN,
    ] {
        let added = ntp_add(ntp_base, d);
        let diff = ntp_duration(added, ntp_base);
        out.push(format!("ntp_math\t{d}\t{added:016x}\t{diff}"));
    }
    for d in [
        0i64,
        MILLISECOND,
        -MILLISECOND,
        33_333 * 1_000,
        30 * 3600 * SECOND,
    ] {
        out.push(format!(
            "rtp_ticks\t{d}\t{}\t{}",
            rtp_ticks(d, 90_000),
            rtp_ticks(d, 48_000)
        ));
    }
    out.push(format!("server_ntp\t{:016x}", server_ntp(base)));
    {
        let table = SourceTimingTable::new();
        table.bind("pub", 1, 101);
        table.bind("pub", 2, 102);
        let ntp0: u64 = 0xee00_0000u64 << 32;
        let ok1 = table.observe(
            "pub",
            101,
            &SenderReport {
                ssrc: 1,
                ntp_time: ntp0,
                rtp_time: 1000,
                ..SenderReport::default()
            },
            90_000,
            base,
        );
        let ok2 = table.observe(
            "pub",
            102,
            &SenderReport {
                ssrc: 2,
                ntp_time: ntp0,
                rtp_time: 777_777,
                ..SenderReport::default()
            },
            90_000,
            base,
        );
        let ok_reord = table.observe(
            "pub",
            101,
            &SenderReport {
                ssrc: 1,
                ntp_time: ntp0.wrapping_sub(1u64 << 32),
                rtp_time: 500,
                ..SenderReport::default()
            },
            90_000,
            base.add(SECOND),
        );
        let ok_step = table.observe(
            "pub",
            101,
            &SenderReport {
                ssrc: 1,
                ntp_time: ntp0.wrapping_sub(1u64 << 32),
                rtp_time: 91_000,
                ..SenderReport::default()
            },
            90_000,
            base.add(SECOND),
        );
        table.bind("pub", 1, 103);
        let _ = table.observe(
            "pub",
            103,
            &SenderReport {
                ssrc: 1,
                ntp_time: ntp0,
                rtp_time: 1000,
                ..SenderReport::default()
            },
            90_000,
            base,
        );
        let (off, ok_off) =
            match table.preserving_offset("pub", 1, 5000, 2, 777_777 + 2 * 90_000, base) {
                Some(v) => (v, true),
                None => (0, false),
            };
        let eq = table.output_mappings_equal("pub", 1, 5000, 2, off, base);
        out.push(format!(
            "src_timing\t{ok1}\t{ok2}\t{ok_reord}\t{ok_step}\t{off}:{ok_off}\t{eq}"
        ));

        let st = Arc::new(SourceTimingTable::new());
        st.bind("pub", 1, 1);
        st.bind("pub", 2, 2);
        st.observe(
            "pub",
            1,
            &SenderReport {
                ssrc: 1,
                ntp_time: ntp0 | 0x1234_5678,
                rtp_time: 0,
                ..SenderReport::default()
            },
            48_000,
            base,
        );
        st.observe(
            "pub",
            2,
            &SenderReport {
                ssrc: 2,
                ntp_time: ntp0 | 0x1234_5678,
                rtp_time: 1_000_000,
                ..SenderReport::default()
            },
            48_000,
            base,
        );
        let reg = Arc::new(MediaEgressRegistry::new());
        let es = MediaEgressStream::new(reg);
        es.timing().observe_sent(
            &RtpHeader {
                ssrc: 99,
                timestamp: 480,
                ..RtpHeader::default()
            },
            10,
            "pub",
            1,
            480,
            0,
            Some(&st),
            base,
        );
        let (sr1, gen1) = es.timing().build_sender_report(&st, 48_000, base).unwrap();
        let c1 = es.timing().commit_report(&sr1, gen1, base);
        es.timing().observe_reception(
            &ReceptionReport {
                ssrc: 99,
                last_sender_report: ((sr1.ntp_time >> 16) & 0xffff_ffff) as u32,
                delay: 6554,
                ..ReceptionReport::default()
            },
            base.add(150 * MILLISECOND),
        );
        let (rtt, _) = es.timing().round_trip();
        es.timing().observe_sent(
            &RtpHeader {
                ssrc: 99,
                timestamp: 960,
                ..RtpHeader::default()
            },
            10,
            "pub",
            2,
            1_000_480,
            0,
            Some(&st),
            base.add(20 * MILLISECOND),
        );
        let ok_hold = es
            .timing()
            .build_sender_report(&st, 48_000, base.add(30 * MILLISECOND))
            .is_some();
        let at2 = base.add(20 * MILLISECOND + TIMING_GENERATION_HOLDOFF);
        let (sr2, gen2) = es.timing().build_sender_report(&st, 48_000, at2).unwrap();
        out.push(format!(
            "egress_timing\ttrue:{gen1}:{:016x}:{}:{c1}\t{rtt}\t{ok_hold}\ttrue:{gen2}:{}",
            sr1.ntp_time, sr1.rtp_time, sr2.rtp_time
        ));
    }

    // 9. Upstream timing diagnostics
    {
        let ext_id = timing_extension_id(&[(3, TIMING_TRANSPORT_URI)]);
        let dup_id = timing_extension_id(&[(3, TIMING_TRANSPORT_URI), (4, TIMING_TRANSPORT_URI)]);
        let fb = TwccFeedback {
            sender_ssrc: 10,
            media_ssrc: 999,
            base_sequence_number: 65535,
            packet_status_count: 3,
            reference_time: 0x00ff_ffff,
            fb_pkt_count: 255,
            packet_chunks: vec![TwccChunk::StatusVector {
                chunk_type: 1,
                symbol_size: 1,
                symbol_list: vec![1, 0, 2],
            }],
            recv_deltas: vec![
                Some(TwccRecvDelta {
                    kind: 1,
                    delta_us: 250,
                }),
                Some(TwccRecvDelta {
                    kind: 2,
                    delta_us: -500,
                }),
            ],
        };
        let (row, budget) = copy_timing_feedback(&fb).unwrap();
        out.push(format!(
            "twcc_copy\t{ext_id}\t{dup_id}\ttrue\t{budget}\t{:04x}\t{}",
            row.chunks[0],
            fmt_go_slice(&row.deltas_us)
        ));

        let bad_twcc = [
            TwccFeedback {
                packet_status_count: 1,
                packet_chunks: vec![TwccChunk::RunLength {
                    chunk_type: 0,
                    packet_status_symbol: 1,
                    run_length: 1,
                }],
                recv_deltas: vec![Some(TwccRecvDelta {
                    kind: 1,
                    delta_us: 251,
                })],
                ..TwccFeedback::default()
            },
            TwccFeedback {
                packet_status_count: 1,
                packet_chunks: vec![TwccChunk::RunLength {
                    chunk_type: 0,
                    packet_status_symbol: 1,
                    run_length: 0,
                }],
                recv_deltas: vec![Some(TwccRecvDelta {
                    kind: 1,
                    delta_us: 250,
                })],
                ..TwccFeedback::default()
            },
            TwccFeedback {
                packet_status_count: 2,
                packet_chunks: vec![TwccChunk::RunLength {
                    chunk_type: 0,
                    packet_status_symbol: 1,
                    run_length: 2,
                }],
                recv_deltas: vec![Some(TwccRecvDelta {
                    kind: 1,
                    delta_us: 250,
                })],
                ..TwccFeedback::default()
            },
            TwccFeedback {
                packet_status_count: 1,
                packet_chunks: vec![TwccChunk::StatusVector {
                    chunk_type: 1,
                    symbol_size: 0,
                    symbol_list: vec![2],
                }],
                recv_deltas: vec![Some(TwccRecvDelta {
                    kind: 2,
                    delta_us: -250,
                })],
                ..TwccFeedback::default()
            },
        ];
        for (i, bad) in bad_twcc.iter().enumerate() {
            let err = copy_timing_feedback(bad).unwrap_err();
            out.push(format!("twcc_err\t{i}\t{err}"));
        }

        let s = UpstreamTimingSession::new(
            StreamTimingRequest {
                route: StreamRouteRequest {
                    ssrc: 42,
                    generation: 7,
                    route_token: "tok".to_owned(),
                    ..StreamRouteRequest::default()
                },
                peer_id: "p1".to_owned(),
                ingress_started_at: 1000,
            },
            base,
            true,
        );
        let mut h = RtpHeader {
            version: 2,
            ssrc: 42,
            sequence_number: 65535,
            ..RtpHeader::default()
        };
        h.set_extension(3, vec![0xff, 0xff]).unwrap();
        s.record_rtp(&h, 3, base.add(10 * MILLISECOND));
        let idx = s.begin_feedback(&[fb], base.add(20 * MILLISECOND));
        let unsettled_json =
            serde_json::to_string(&s.snapshot(base.add(22 * MILLISECOND))).unwrap();
        out.push(format!("upstream_diag_json\tunsettled\t{unsettled_json}"));
        s.end_feedback(&idx, 28, true, base.add(25 * MILLISECOND));
        s.begin_read_stage(1, "ordinary", Time::default(), base.add(5 * MILLISECOND));
        s.end_read_stage(
            1,
            "ordinary",
            base.add(5 * MILLISECOND),
            base.add(30 * MILLISECOND),
            "packet",
        );
        s.stop("complete", base.add(50 * MILLISECOND));
        let snap = s.snapshot(base.add(60 * MILLISECOND));
        let rs = snap.read_stages.as_ref().unwrap();
        out.push(format!(
            "upstream_diag\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}:{}",
            snap.reason,
            snap.settled,
            snap.complete,
            snap.rtp_count,
            snap.feedback_count,
            snap.budget_bytes,
            rs.rows.as_ref().unwrap().len(),
            rs.read_rtp.count,
            rs.read_rtp.max_us
        ));
        let settled_data_json = serde_json::to_string(&snap).unwrap();
        out.push(format!(
            "upstream_diag_json\tsettled_data\t{settled_data_json}"
        ));
        s.expire();
        let expired_json = serde_json::to_string(&s.snapshot(base.add(70 * MILLISECOND))).unwrap();
        out.push(format!("upstream_diag_json\texpired\t{expired_json}"));

        let s_empty = UpstreamTimingSession::new(
            StreamTimingRequest {
                route: StreamRouteRequest {
                    ssrc: 42,
                    generation: 8,
                    route_token: "empty".to_owned(),
                    ..StreamRouteRequest::default()
                },
                peer_id: "p2".to_owned(),
                ingress_started_at: 2000,
            },
            base,
            true,
        );
        s_empty.stop("complete", base.add(15 * MILLISECOND));
        let settled_empty_json =
            serde_json::to_string(&s_empty.snapshot(base.add(20 * MILLISECOND))).unwrap();
        out.push(format!(
            "upstream_diag_json\tsettled_empty\t{settled_empty_json}"
        ));
    }

    // 10. Media pacer & egress
    {
        let reg = Arc::new(MediaEgressRegistry::new());
        let s = MediaEgressStream::new(reg);
        s.set_output_ssrc(500);
        let mut pkt = mk_pkt(500, 10, 900, true, &[0x65, 1, 2, 3]);
        pkt.header.csrc = vec![77];
        let ticket = MediaTicket {
            delivery: MediaDelivery {
                sender_id: "pub".to_owned(),
                recipient_id: "sub".to_owned(),
                slot: SLOT_CAM.to_owned(),
                ..MediaDelivery::default()
            },
            video_source: 500,
            ..MediaTicket::default()
        };
        let prepared = s.prepare(&pkt, ticket, base);
        let prep = prepared.as_ref().unwrap();
        let mut restored_csrc = Vec::new();
        let res = s.write_result_kind(
            &prep.header,
            &prep.payload,
            MediaPacketKind::Primary,
            base,
            |h, p| {
                restored_csrc = h.csrc.clone();
                Ok(h.marshal_size() + p.len())
            },
        );
        let mut rtx_hdr = prep.header.clone();
        rtx_hdr.ssrc = 600;
        let rk = queued_repair_key(1, false, 600, &rtx_hdr, &[0x00, 0x0a, 0x99]);
        let r_invalid = s.write_result_kind(
            &RtpHeader {
                ssrc: 500,
                ..RtpHeader::default()
            },
            &[1],
            MediaPacketKind::Primary,
            base,
            |_, _| Ok(0),
        );
        let (f1, ok_b1) = s.back_off(false, base);
        let (f2, ok_b2) = s.back_off(false, base);
        s.stop();
        let r_inactive = s.write_result_kind(
            &prep.header,
            &prep.payload,
            MediaPacketKind::Primary,
            base,
            |_, _| Ok(0),
        );
        out.push(format!(
            "media_egress\t{}:{}:{}\t{}:{}:{}:{}\t{}:{}\t{}\t{}:{}:{}:{}\t{}",
            prepared.is_some(),
            prep.header.csrc[0],
            prep.header.csrc[1],
            res.bytes,
            res.reason as u8,
            res.error.is_none(),
            fmt_go_slice(&restored_csrc),
            rk.ticket,
            rk.sequence,
            r_invalid.reason as u8,
            f1,
            ok_b1,
            f2,
            ok_b2,
            r_inactive.reason as u8
        ));
    }
    {
        let p = MediaPacer::new_manual(base, None);
        p.set_target_bitrate(800_000);
        let d0 = p.video_drain(0);
        let d1 = p.video_drain(15_000);
        p.set_target_bitrate(0);
        let d_zero = p.video_drain(1);
        p.set_target_bitrate(800_000);
        p.add_stream(
            1,
            noxa_webrtc::PacedStreamConfig::default(),
            Arc::new(|_, _| Ok(1)),
        );
        // Populate 6 of 10 bins with 15000 bytes each -> 150 KB/s > 1.2 * 100 KB/s
        for i in 0..6i64 {
            let hdr = RtpHeader {
                version: 2,
                ssrc: 1,
                ..RtpHeader::default()
            };
            // 15000 bytes total = 12 byte header + 14988 byte payload
            p.write_at(&hdr, &vec![0u8; 14_988], base.add(i * MEDIA_INPUT_BIN))
                .unwrap();
        }
        let overloaded = p.source_overloaded(base.add(5 * MEDIA_INPUT_BIN));
        out.push(format!("media_pacer\t{d0}\t{d1}\t{d_zero}\t{overloaded}"));

        // MediaPacer tick/drain: video primary + RTX coalescing + audio lane
        let dp = MediaPacer::new_manual(base, None);
        dp.set_target_bitrate(10_000_000);
        dp.set_rtx_seed_for_test(500);
        let vid_sent = Arc::new(Mutex::new(Vec::<RtpHeader>::new()));
        let vs = Arc::clone(&vid_sent);
        let aud_sent = Arc::new(Mutex::new(Vec::<RtpHeader>::new()));
        let as_ = Arc::clone(&aud_sent);
        dp.add_stream(
            11,
            PacedStreamConfig {
                twcc_id: 3,
                audio: false,
                rtx_ssrc: 22,
                ..PacedStreamConfig::default()
            },
            Arc::new(move |h, payload| {
                vs.lock().unwrap().push(h.clone());
                Ok(h.marshal_size() + payload.len())
            }),
        );
        dp.add_stream(
            33,
            PacedStreamConfig {
                audio: true,
                ..PacedStreamConfig::default()
            },
            Arc::new(move |h, payload| {
                as_.lock().unwrap().push(h.clone());
                Ok(h.marshal_size() + payload.len())
            }),
        );
        let prim_hdr = RtpHeader {
            version: 2,
            ssrc: 11,
            sequence_number: 1,
            timestamp: 90,
            csrc: vec![0, 99],
            ..RtpHeader::default()
        };
        let rtx_hdr = RtpHeader {
            version: 2,
            ssrc: 22,
            sequence_number: 0,
            timestamp: 90,
            csrc: vec![0, 99],
            ..RtpHeader::default()
        };
        let rtx_payload = [0x00u8, 0x01, 0xaa, 0xbb];
        dp.write_at(&prim_hdr, &[0u8; 20], base).unwrap();
        dp.write_at(&rtx_hdr, &rtx_payload, base).unwrap();
        dp.write_at(&rtx_hdr, &rtx_payload, base).unwrap();
        dp.write_at(
            &RtpHeader {
                version: 2,
                ssrc: 33,
                sequence_number: 7,
                timestamp: 960,
                ..RtpHeader::default()
            },
            &[1, 2, 3, 4],
            base,
        )
        .unwrap();
        dp.drain_audio(base.add(5 * MILLISECOND));
        dp.tick_video(base.add(5 * MILLISECOND));
        let diag = dp.diagnostic_snapshot(base.add(5 * MILLISECOND));
        dp.close();
        let vs_guard = vid_sent.lock().unwrap();
        let as_guard = aud_sent.lock().unwrap();
        let v0_ext = vs_guard[0].get_extension(3).unwrap();
        let v1_ext = vs_guard[1].get_extension(3).unwrap();
        let v0_twcc = u16::from_be_bytes([v0_ext[0], v0_ext[1]]);
        let v1_twcc = u16::from_be_bytes([v1_ext[0], v1_ext[1]]);
        out.push(format!(
            "media_pacer_drain\t{}:{}:{}\t{}:{}:{}\t{}:{}\t{}:{}:{}",
            vs_guard[0].ssrc,
            vs_guard[0].sequence_number,
            v0_twcc,
            vs_guard[1].ssrc,
            vs_guard[1].sequence_number,
            v1_twcc,
            as_guard[0].ssrc,
            as_guard[0].sequence_number,
            diag.sent_packets,
            diag.sent_bytes,
            diag.coalesced_repairs
        ));
    }

    // 11. Video watch state machine & startup sequencing
    {
        let mut mgr = VideoWatchManager::new();
        mgr.join_channel(1, "pub");
        mgr.join_channel(1, "subA");
        mgr.join_channel(1, "subB");
        let pub_res = mgr.publish_video_with_formats(
            "pub",
            SLOT_SCREEN,
            0,
            true,
            "source",
            &["vp8", "h264", "h265"],
            120,
            1,
        );
        let gen1 = *pub_res.as_ref().unwrap();
        let sess_a = mgr.video_watch_session("subA");
        let sess_b = mgr.video_watch_session("subB");
        let a1 = mgr.watch_video_with_formats(
            "subA",
            "pub",
            SLOT_SCREEN,
            gen1,
            1,
            sess_a,
            true,
            &["vp8", "h264", "h265"],
            120,
        );
        let a1_dup = mgr.watch_video_with_formats(
            "subA",
            "pub",
            SLOT_SCREEN,
            gen1,
            1,
            sess_a,
            true,
            &["vp8", "h264", "h265"],
            120,
        );
        let a2 = mgr.watch_video_with_formats(
            "subA",
            "pub",
            SLOT_SCREEN,
            gen1,
            2,
            sess_a,
            true,
            &["vp8", "h264", "h265"],
            120,
        );
        let b1 = mgr.watch_video_with_formats(
            "subB",
            "pub",
            SLOT_SCREEN,
            gen1,
            1,
            sess_b,
            true,
            &["vp8", "h264"],
            0,
        );
        let pubs_pub = mgr.video_publications("pub");
        let pubs_sub = mgr.video_publications("subA");
        let (watching, watchers) = mgr.video_watch_pairs("pub");
        let q_low = mgr.set_stream_video_quality("subA", "pub", SLOT_SCREEN, gen1, sess_a, "low");
        let q_high = mgr.set_stream_video_quality("subA", "pub", SLOT_SCREEN, gen1, sess_a, "high");
        let _ = mgr.watch_video_with_formats(
            "subB",
            "pub",
            SLOT_SCREEN,
            gen1,
            2,
            sess_b,
            false,
            &["vp8", "h264"],
            0,
        );
        let pubs_after = mgr.video_publications("pub");
        let e_stale = mgr.watch_video_with_formats(
            "subB",
            "pub",
            SLOT_SCREEN,
            gen1,
            1,
            sess_b,
            true,
            &["vp8"],
            0,
        );
        out.push(format!(
            "watch_pub\t{gen1}:{}\t{sess_a}:{sess_b}\t{}:{}\t{}:{}\t{}:{}\t{}:{}",
            pub_res.is_ok(),
            a1.as_ref().copied().unwrap_or(false),
            a1.is_ok(),
            a1_dup.as_ref().copied().unwrap_or(false),
            a1_dup.is_ok(),
            a2.as_ref().copied().unwrap_or(false),
            a2.is_ok(),
            b1.as_ref().copied().unwrap_or(false),
            b1.is_ok(),
        ));
        out.push(format!(
            "watch_view\t{}:{}:{}:{}\t{}:{}\t{}:{}\t{}:{}\t{}:{}\t{}",
            pubs_pub[0].viewer_count.unwrap(),
            pubs_pub[0].upload_active.unwrap(),
            pubs_pub[0].codec,
            pubs_pub[0].hevc_level_id,
            pubs_sub[0].viewer_count.is_none(),
            fmt_go_slice(&pubs_sub[0].viewers),
            watching.len(),
            watchers.len(),
            q_low.is_err(),
            q_high.is_ok(),
            pubs_after[0].codec,
            pubs_after[0].hevc_level_id,
            matches!(e_stale, Err(VideoWatchError::WatchStaleOrUnavailable)),
        ));
        out.push(format!(
            "watch_helpers\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            watch_slot(SLOT_CAM),
            watch_slot(SLOT_SCREEN),
            watch_slot(SLOT_SCREEN_AUDIO),
            watch_slot(SLOT_MIC),
            fmt_go_slice(layer_fallback("f")),
            fmt_go_slice(layer_fallback("h")),
            fmt_go_slice(layer_fallback("q")),
        ));
    }

    // 12. Opus per-channel SDP fmtp rewriting
    {
        let cfgs = [
            ChannelAudio::default(),
            ChannelAudio {
                bitrate: 0,
                fec: true,
                dtx: false,
                stereo: false,
            },
            ChannelAudio {
                bitrate: 64_000,
                fec: true,
                dtx: true,
                stereo: false,
            },
            ChannelAudio {
                bitrate: 96_000,
                fec: false,
                dtx: false,
                stereo: true,
            },
            ChannelAudio {
                bitrate: 128_000,
                fec: true,
                dtx: false,
                stereo: true,
            },
        ];
        for (i, c) in cfgs.iter().enumerate() {
            out.push(format!(
                "opus_cfg\t{i}\t{}\t{}\t{}",
                c.is_zero(),
                c.is_music(),
                c.fmtp()
            ));
        }
        let sdp_crlf = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 9\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10;useinbandfec=1\r\na=rtpmap:9 G722/8000\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n";
        let sdp_insert = "v=0\nm=audio 9 UDP/TLS/RTP/SAVPF 111\na=rtpmap:111 opus/48000/2\nm=audio 9 UDP/TLS/RTP/SAVPF 109\na=rtpmap:109 opus/48000/2\na=fmtp:109 old=1\n";
        let r1 = rewrite_opus_fmtp(
            sdp_crlf,
            ChannelAudio {
                bitrate: 128_000,
                fec: true,
                dtx: false,
                stereo: true,
            },
        );
        let r2 = rewrite_opus_fmtp(
            sdp_insert,
            ChannelAudio {
                bitrate: 48_000,
                fec: false,
                dtx: true,
                stereo: false,
            },
        );
        let esc = |s: String| s.replace('\r', "\\r").replace('\n', "\\n");
        out.push(format!("opus_sdp\t0\t{}", esc(r1)));
        out.push(format!("opus_sdp\t1\t{}", esc(r2)));
    }

    // 13. Remote ICE SSRF policy
    {
        for (i, bad) in ["not-a-cidr", "10.0.0.0/33", "::ffff:10.0.0.0/104"]
            .iter()
            .enumerate()
        {
            out.push(format!(
                "ice_bad_cidr\t{i}\t{}",
                RemoteIcePolicy::new(&[*bad], false).is_err()
            ));
        }
        let pol_default = RemoteIcePolicy::new(&[], false).unwrap();
        let pol_loop = RemoteIcePolicy::new(&[], true).unwrap();
        let pol_allow =
            RemoteIcePolicy::new(&["10.0.0.0/8", "fc00::/7", "100.64.0.0/10"], false).unwrap();
        let ips = [
            "8.8.8.8",
            "127.0.0.1",
            "10.1.2.3",
            "100.64.0.1",
            "169.254.169.254",
            "224.0.0.1",
            "240.0.0.1",
            "0.0.0.1",
            "2606:4700:4700::1111",
            "::1",
            "fd00::1",
            "fe80::1",
            "ff02::1",
            "64:ff9b::7f00:1",
            "64:ff9b::808:808",
            "64:ff9b:1::808:808",
            "2002:a00:1::1",
            "2002:808:808::1",
            "2001:0::ffff:ffff:80ff:fffe",
            "2001:0::ffff:ffff:f7f7:f7f7",
        ];
        for ip_str in ips {
            let ip: IpAddr = ip_str.parse().unwrap();
            out.push(format!(
                "ice_ip\t{ip_str}\t{}\t{}\t{}",
                pol_default.permits(ip),
                pol_loop.permits(ip),
                pol_allow.permits(ip)
            ));
        }
    }

    // 14. Echo scope & Whisper scope
    {
        let mut echo = EchoScope::new();
        echo.set_echo_channel(99);
        let mut members: HashMap<i64, BTreeSet<String>> = HashMap::new();
        members.insert(99, BTreeSet::from(["echoA".to_owned(), "echoB".to_owned()]));
        members.insert(1, BTreeSet::from(["alice".to_owned(), "bob".to_owned()]));
        members.insert(2, BTreeSet::from(["carol".to_owned()]));
        let mut client_chan = HashMap::new();
        client_chan.insert("echoA".to_owned(), 99);
        client_chan.insert("echoB".to_owned(), 99);
        client_chan.insert("alice".to_owned(), 1);
        client_chan.insert("bob".to_owned(), 1);
        client_chan.insert("carol".to_owned(), 2);
        echo.refresh(&members, &client_chan);

        let ep_a = echo.member_epoch("echoA");
        let ep_b = echo.member_epoch("echoB");
        let pub_same = echo.echo_publisher_allowed("echoA", "echoA", &client_chan);
        let pub_cross = echo.echo_publisher_allowed("echoA", "echoB", &client_chan);
        let pub_norm = echo.echo_publisher_allowed("alice", "bob", &client_chan);
        let allow_res = [
            echo.echo_allowed(&MediaDelivery {
                sender_id: "echoA".to_owned(),
                recipient_id: "echoA".to_owned(),
                echo_epoch: ep_a,
                ..MediaDelivery::default()
            }),
            echo.echo_allowed(&MediaDelivery {
                sender_id: "echoA".to_owned(),
                recipient_id: "echoB".to_owned(),
                echo_epoch: ep_a,
                ..MediaDelivery::default()
            }),
            echo.echo_allowed(&MediaDelivery {
                sender_id: "echoA".to_owned(),
                recipient_id: "echoA".to_owned(),
                echo_epoch: ep_a,
                tap: true,
                ..MediaDelivery::default()
            }),
            echo.echo_allowed(&MediaDelivery {
                sender_id: "echoA".to_owned(),
                recipient_id: "echoA".to_owned(),
                echo_epoch: ep_a + 1,
                ..MediaDelivery::default()
            }),
            echo.echo_allowed(&MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "bob".to_owned(),
                echo_epoch: 0,
                ..MediaDelivery::default()
            }),
            echo.echo_allowed(&MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "echoA".to_owned(),
                echo_epoch: 0,
                ..MediaDelivery::default()
            }),
        ];
        out.push(format!(
            "echo_scope\t{}:{}\t{pub_same}:{pub_cross}:{pub_norm}\t{}",
            ep_a > 0,
            ep_b > 0 && ep_b != ep_a,
            fmt_go_slice(&allow_res)
        ));

        let mut wt = WhisperScopeTable::new();
        let mut whispers = BTreeMap::new();
        whispers.insert(
            "alice".to_owned(),
            WhisperConfig {
                active: true,
                clients: BTreeSet::from(["carol".to_owned()]),
                ..WhisperConfig::default()
            },
        );
        wt.refresh(&mut whispers, &echo, &members, &client_chan);
        whispers.insert(
            "echoA".to_owned(),
            WhisperConfig {
                active: true,
                clients: BTreeSet::from(["carol".to_owned()]),
                ..WhisperConfig::default()
            },
        );
        wt.refresh(&mut whispers, &echo, &members, &client_chan);
        let w_alice = wt.scope_of("alice").unwrap();
        let w_echo = wt.scope_of("echoA").unwrap();
        let w_checks = [
            wt.whisper_allowed(&MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "carol".to_owned(),
                slot: SLOT_MIC.to_owned(),
                whisper: true,
                whisper_revision: w_alice.revision,
                ..MediaDelivery::default()
            }),
            wt.whisper_allowed(&MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "bob".to_owned(),
                slot: SLOT_MIC.to_owned(),
                whisper: true,
                whisper_revision: w_alice.revision,
                ..MediaDelivery::default()
            }),
            wt.whisper_allowed(&MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "carol".to_owned(),
                slot: SLOT_MIC.to_owned(),
                whisper: true,
                whisper_revision: w_alice.revision,
                tap: true,
                ..MediaDelivery::default()
            }),
            wt.whisper_allowed(&MediaDelivery {
                sender_id: "alice".to_owned(),
                recipient_id: "carol".to_owned(),
                slot: SLOT_MIC.to_owned(),
                whisper: true,
                whisper_revision: w_alice.revision + 1,
                ..MediaDelivery::default()
            }),
            wt.whisper_allowed(&MediaDelivery {
                sender_id: "echoA".to_owned(),
                recipient_id: "carol".to_owned(),
                slot: SLOT_MIC.to_owned(),
                whisper: false,
                whisper_revision: w_echo.revision,
                ..MediaDelivery::default()
            }),
        ];
        out.push(format!(
            "whisper_scope\t{}:{}\t{}:{}\t{}",
            w_alice.active,
            w_alice.revision,
            w_echo.active,
            w_echo.revision,
            fmt_go_slice(&w_checks)
        ));
    }

    // 15. Publisher access SDP sanitizeOffer
    {
        let offer = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=msid:noxa-stream-keep noxa-track-keep\r\na=ssrc:1 msid:noxa-stream-keep noxa-track-keep\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=msid:noxa-stream-stale noxa-track-stale\r\na=ssrc:2 msid:noxa-stream-stale noxa-track-stale\r\na=ssrc-group:FID 2 3\r\na=sendonly\r\n";
        let unann = unannounced_outputs([("noxa-stream-keep", "noxa-track-keep")], offer);
        let current = HashSet::from(["noxa-stream-keep noxa-track-keep".to_owned()]);
        let (san, removed) = sanitize_offer(&current, offer);
        let esc = san.replace('\r', "\\r").replace('\n', "\\n");
        out.push(format!("sanitize_offer\t{unann}\t{removed}\t{esc}"));
    }

    // 16. Video limits validation & token bucket
    {
        let cases = [
            (0i64, VideoBounds::default()),
            (-1, VideoBounds::default()),
            (100_000_001, VideoBounds::default()),
            (
                8_000_000,
                VideoBounds {
                    width: 1280,
                    height: 720,
                },
            ),
            (
                8_000_000,
                VideoBounds {
                    width: 1280,
                    height: 0,
                },
            ),
        ];
        for (i, (bps, b)) in cases.iter().enumerate() {
            out.push(format!(
                "video_limits_val\t{i}\t{}",
                validate_video_limits(*bps, *b).is_ok()
            ));
        }
        let lim = VideoLimitsState::new();
        lim.set_video_limits(
            8000,
            VideoBounds {
                width: 1280,
                height: 720,
            },
        )
        .unwrap();
        let pol1 = lim.policy_snapshot();
        let ok_a = lim.allow_video_packet("pub", true, 600, base);
        let ok_b = lim.allow_video_packet("pub", true, 500, base);
        let ok_c = lim.allow_video_packet("pub", true, 500, base.add(200 * MILLISECOND));
        let ok_d = lim.allow_video_packet("ghost", false, 10, base);
        out.push(format!(
            "video_limits_bkt\t{}:{}\t{ok_a}\t{ok_b}\t{ok_c}\t{ok_d}",
            pol1.revision, pol1.bounds_revision
        ));
    }

    // 17. Bounded TWCC feedback & NACK receipt filter
    {
        let fb = TransportLayerCc {
            base_sequence_number: 65534,
            packet_status_count: 4,
            packet_chunks: vec![
                PacketStatusChunk::RunLength {
                    packet_status_symbol: 1,
                    run_length: 2,
                },
                PacketStatusChunk::StatusVector {
                    symbol_list: vec![1, 0, 2, 1],
                },
            ],
            ..TransportLayerCc::default()
        };
        let b_zero = bounded_transport_feedback(&fb, 0);
        let b_short = bounded_transport_feedback(&fb, 3);
        let b_wrap = bounded_transport_feedback(&fb, 65538);
        let vec_len = match b_wrap.as_ref().and_then(|v| v.packet_chunks.get(1)) {
            Some(PacketStatusChunk::StatusVector { symbol_list }) => symbol_list.len(),
            _ => 0,
        };
        out.push(format!(
            "bounded_twcc\t{}\t{}\t{}:{vec_len}",
            b_zero.is_none(),
            b_short.is_none(),
            b_wrap.is_some()
        ));

        let f = RepairNackFilter::new();
        let tok = f.bind_remote_stream(77, MIME_TYPE_VP8).unwrap();
        let mut cur = None;
        observe_repair_receipt(&mut cur, &mk_pkt(77, 100, 90, false, &[1]), Some(&tok), 0);
        observe_repair_receipt(&mut cur, &mk_pkt(77, 102, 180, false, &[1]), None, 88);
        let rem = f
            .filter_nack(&TransportLayerNack {
                sender_ssrc: 0,
                media_ssrc: 77,
                nacks: vec![NackPair {
                    packet_id: 100,
                    lost_packets: 0b11,
                }],
            })
            .unwrap()
            .nacks[0];
        let suppressed = f.filter_nack(&TransportLayerNack {
            sender_ssrc: 0,
            media_ssrc: 77,
            nacks: vec![NackPair {
                packet_id: 100,
                lost_packets: 0b10,
            }],
        });
        out.push(format!(
            "nack_receipt\t{}:{}\t{}",
            rem.packet_id,
            rem.lost_packets,
            usize::from(suppressed.is_some())
        ));
    }

    // 18. Keyframe, audio ingress, voice receiver report & stream route diagnostics
    {
        let vd = VideoIngressDiagnostic::new(55, base);
        vd.record_keyframe_request(
            KeyframeRequestReason::WatchStart,
            KeyframeRequestOutcome::Requested,
            None,
        );
        vd.record_keyframe_request(
            KeyframeRequestReason::WatchStart,
            KeyframeRequestOutcome::WriteSucceeded,
            Some(base),
        );
        vd.record_keyframe_request(
            KeyframeRequestReason::WatchStart,
            KeyframeRequestOutcome::WriteFailed,
            Some(base.add(SECOND)),
        );
        vd.record_keyframe_request(
            KeyframeRequestReason::ViewerFeedback,
            KeyframeRequestOutcome::Deferred,
            Some(base),
        );
        let ks = vd.keyframe_request_snapshot().unwrap();
        out.push(format!(
            "kf_diag\t{}:{}:{}\t{}",
            ks.watch_start.requests,
            ks.watch_start.write_succeeded,
            ks.watch_start.write_failed,
            ks.viewer_feedback.deferred
        ));

        let ad = AudioIngressDiagnostic::new(9, base);
        ad.observe(&mk_pkt(500, 1, 0, false, &[1, 2, 3, 4]), base);
        ad.observe(
            &mk_pkt(500, 2, 960, false, &[1, 2, 3, 4]),
            base.add(20 * MILLISECOND),
        );
        ad.observe(
            &mk_pkt(500, 3, 1920, false, &[1, 2, 3, 4]),
            base.add(21 * MILLISECOND),
        );
        let asnap = ad.snapshot(base.add(50 * MILLISECOND)).unwrap();
        out.push(format!(
            "audio_diag\t{}\t{}\t{}\t{}\t{:.4}\t{:.1}\t{}",
            asnap.publication,
            asnap.packets,
            asnap.bytes,
            asnap.age_ms,
            asnap.jitter_ms,
            asnap.max_gap_ms,
            asnap.burst_packets
        ));

        for raw_lost in [0u32, 12, 0x00ff_ffff, 0x0080_0000] {
            let track = voice_server_track_from_report(
                "pub",
                SLOT_MIC,
                &ReceptionReport {
                    ssrc: 1,
                    total_lost: raw_lost,
                    ..ReceptionReport::default()
                },
                base,
                base,
            );
            out.push(format!(
                "voice_lost24\t{raw_lost:06x}\t{}",
                track.packets_lost
            ));
        }

        let cand_l = validate_stream_route_candidate(1, "198.51.100.1", 5000, "udp", "host");
        let cand_r = validate_stream_route_candidate(1, "203.0.113.2", 6000, "udp", "srflx");
        let cand_bad = validate_stream_route_candidate(1, "0.0.0.0", 5000, "udp", "host");
        let req = StreamRouteRequest {
            publisher_id: "pub".to_owned(),
            slot: SLOT_SCREEN.to_owned(),
            generation: 3,
            ssrc: 777,
            route_token: String::new(),
        };
        let route =
            evaluate_stream_route(&req, 7, "f", base.unix_nano() / MILLISECOND, base, || {
                Ok(SelectedStreamRoute {
                    peer_id: "pc-1".to_owned(),
                    local_ufrag: "lu".to_owned(),
                    remote_ufrag: "ru".to_owned(),
                    local: cand_l.clone().unwrap(),
                    remote: cand_r.clone().unwrap(),
                })
            });
        out.push(format!(
            "stream_route\t{}:{}:{}\t{}\t{}",
            cand_l.is_some(),
            cand_r.is_some(),
            cand_bad.is_some(),
            route.is_ok(),
            route.unwrap().route_token
        ));
    }

    // 19. RTP packet & RTCP Goodbye wire marshaling parity
    {
        let mut p = RtpPacket {
            header: RtpHeader {
                version: 2,
                marker: true,
                payload_type: 111,
                sequence_number: 42,
                timestamp: 48_000,
                ssrc: 9001,
                csrc: vec![10, 20],
                ..RtpHeader::default()
            },
            payload: vec![0xde, 0xad, 0xbe, 0xef],
            padding_size: 0,
        };
        p.header.set_extension(3, vec![0x12, 0x34]).unwrap();
        let raw_p = p.marshal().unwrap();
        let bye = RtcpGoodbye {
            sources: vec![9001],
            reason: "recording stopped".to_owned(),
        }
        .marshal()
        .unwrap();
        out.push(format!(
            "rtp_wire\t{}\t{}",
            hex_lower(&raw_p),
            hex_lower(&bye)
        ));
    }

    // 20. SDP extension stabilization, budget checks, ICE restart & DTLS fingerprint
    {
        let remote_sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=ice-ufrag:ufrag1\r\na=fingerprint:sha-256 AA:BB:CC\r\na=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\na=extmap:2 http://www.webrtc.org/experiments/rtp-hdrext/abs-send-time\r\n";
        let offer_sdp = "v=0\r\no=- 2 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\na=extmap:2 urn:ietf:params:rtp-hdrext:sdes:mid\r\na=extmap:3 http://www.ietf.org/experiments/rtp-hdrext/abs-send-time\r\n";
        let stab = stabilize_offer_extensions(offer_sdp, remote_sdp);
        out.push(format!(
            "stab_ext\t{}\t{}",
            stab.is_ok(),
            stab.unwrap_or_default().replace("\r\n", "|")
        ));

        let b_ssrc = "a=ssrc:1 cname:x\r\n".repeat(MAX_REMOTE_SSRC_ATTRIBUTES + 1);
        let b_sec = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n".repeat(MAX_REMOTE_MEDIA_SECTIONS + 1);
        let b_cand =
            "a=candidate:1 1 udp 1 127.0.0.1 9 typ host\r\n".repeat(MAX_REMOTE_ICE_CANDIDATES + 1);
        let b_rid = "a=rid:f send\r\n".repeat(MAX_REMOTE_RIDS + 1);
        out.push(format!(
            "sdp_budget\t{}\t{}\t{}\t{}\t{}",
            check_remote_sdp_budget(remote_sdp).is_ok(),
            check_remote_sdp_budget(&b_ssrc) == Err(PeerError::SdpTooManySsrcs),
            check_remote_sdp_budget(&b_sec) == Err(PeerError::SdpTooManyMediaSections),
            check_remote_sdp_budget(&b_cand) == Err(PeerError::TooManyIceCandidates),
            check_remote_sdp_budget(&b_rid) == Err(PeerError::SdpTooManyRids),
        ));

        let cands = description_candidates(
            "a=candidate:1 1 udp 10 127.0.0.1 5000 typ host\r\na=candidate:2 1 udp 20 127.0.0.1 5001 typ host\n",
        );
        out.push(format!("desc_cands\t{}\t{}", cands.len(), cands.join("|")));

        let restart_same = offer_restarts_ice(remote_sdp, "ufrag1");
        let restart_diff = offer_restarts_ice(remote_sdp, "old-ufrag");
        let restart_empty = offer_restarts_ice(remote_sdp, "");
        out.push(format!(
            "ice_restart\t{restart_same}\t{restart_diff}\t{restart_empty}"
        ));

        let fp_ok = remote_fingerprint(remote_sdp);
        let fp_missing = remote_fingerprint("v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n");
        let fp_conflict = remote_fingerprint(
            "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\na=fingerprint:sha-256 AA:BB\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=fingerprint:sha-256 CC:DD\r\n",
        );
        out.push(format!(
            "remote_fp\t{}:{}\t{}\t{}",
            fp_ok.is_ok(),
            fp_ok.unwrap_or_default(),
            fp_missing.is_err(),
            fp_conflict.is_err()
        ));
    }

    // 21. Published video SDP inspection
    {
        let pub_offer = [
            "v=0",
            "o=- 1 1 IN IP4 127.0.0.1",
            "s=-",
            "t=0 0",
            "m=video 9 UDP/TLS/RTP/SAVPF 96 102",
            "a=mid:1",
            "a=sendonly",
            "a=msid:noxa-pub track-cam",
            "a=rtpmap:96 VP8/90000",
            "a=rtpmap:102 H264/90000",
            "a=fmtp:102 profile-level-id=42001f",
            "m=video 9 UDP/TLS/RTP/SAVPF 96",
            "a=mid:2",
            "a=sendrecv",
            "a=ssrc:99 msid:noxa-pub track-scr",
            "a=rtpmap:96 VP8/90000",
            "",
        ]
        .join("\r\n");
        let pub_answer = [
            "v=0",
            "o=- 2 2 IN IP4 127.0.0.1",
            "s=-",
            "t=0 0",
            "m=video 9 UDP/TLS/RTP/SAVPF 96",
            "a=mid:1",
            "a=recvonly",
            "a=rtpmap:96 VP8/90000",
            "m=video 0 UDP/TLS/RTP/SAVPF 96",
            "a=mid:2",
            "a=inactive",
            "a=rtpmap:96 VP8/90000",
            "",
        ]
        .join("\r\n");
        let secs = published_video_sections(&pub_offer, &pub_answer);
        let ok = secs.is_ok();
        let list = secs.unwrap_or_default();
        out.push(format!("pub_vid_cnt\t{ok}\t{}", list.len()));
        for (i, s) in list.iter().enumerate() {
            out.push(format!(
                "pub_vid_sec\t{i}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
                s.mid,
                s.track_id,
                s.offer_direction,
                s.offer_formats.join(","),
                s.answer_port,
                s.answer_direction,
                s.answer_formats.join(","),
                s.rejected()
            ));
        }
    }

    // 22. Native offer validation, usable ICE interface & isVoiceRTP
    {
        let nat_offer = [
            "v=0",
            "o=- 1 1 IN IP4 127.0.0.1",
            "s=-",
            "t=0 0",
            "m=video 9 UDP/TLS/RTP/SAVPF 96",
            "a=sendonly",
            "a=msid:s1 scr-vid",
            "m=audio 9 UDP/TLS/RTP/SAVPF 111",
            "a=sendonly",
            "a=msid:s2 scr-aud",
            "",
        ]
        .join("\r\n");
        let mut s_ok = HashMap::new();
        s_ok.insert("scr-vid".to_owned(), SLOT_SCREEN.to_owned());
        s_ok.insert("scr-aud".to_owned(), SLOT_SCREEN_AUDIO.to_owned());
        let mut s_bad = HashMap::new();
        s_bad.insert("scr-vid".to_owned(), SLOT_CAM.to_owned());
        s_bad.insert("scr-aud".to_owned(), SLOT_SCREEN_AUDIO.to_owned());
        let mut s_wrong = HashMap::new();
        s_wrong.insert("scr-vid".to_owned(), SLOT_SCREEN_AUDIO.to_owned());
        s_wrong.insert("scr-aud".to_owned(), SLOT_SCREEN.to_owned());
        out.push(format!(
            "native_offer\t{}\t{}\t{}",
            check_native_offer(&nat_offer, &s_ok).is_ok(),
            check_native_offer(&nat_offer, &s_bad) == Err(PeerError::NativeSlot),
            check_native_offer(&nat_offer, &s_wrong) == Err(PeerError::NativeSlot),
        ));

        for iface in [
            "eth0", "lo", "wg0", "docker0", "veth123", "virbr0", "br-abc", "VMNET1",
        ] {
            out.push(format!(
                "ice_iface\t{iface}\t{}",
                usable_ice_interface(iface)
            ));
        }

        let mut opus_pkt = [0u8; 12];
        opus_pkt[0] = 0x80;
        opus_pkt[1] = 0x80 | MEDIA_OPUS_PAYLOAD_TYPE;
        let mut vp8_pkt = [0u8; 12];
        vp8_pkt[0] = 0x80;
        vp8_pkt[1] = 96;
        out.push(format!(
            "is_voice_rtp\t{}\t{}\t{}",
            is_voice_rtp(&opus_pkt),
            is_voice_rtp(&vp8_pkt),
            is_voice_rtp(&opus_pkt[..11])
        ));
    }

    // 23. Slot naming, diffing & nativePeerID
    {
        for slot in [SLOT_MIC, SLOT_CAM, SLOT_SCREEN, SLOT_SCREEN_AUDIO] {
            out.push(format!(
                "slot_id\t{slot}\t{}\t{}\t{}",
                slot_track_id("u1", slot),
                slot_stream_id("u1", slot),
                is_default_slot(slot)
            ));
        }
        let (added, removed) = slot_diff(
            &[
                SLOT_MIC.to_owned(),
                SLOT_CAM.to_owned(),
                SLOT_SCREEN.to_owned(),
            ],
            &[
                SLOT_MIC.to_owned(),
                SLOT_CAM.to_owned(),
                SLOT_SCREEN_AUDIO.to_owned(),
            ],
        );
        out.push(format!(
            "slot_diff\t{}\t{}\t{}",
            added.join(","),
            removed.join(","),
            native_peer_id("u1")
        ));
    }

    // 24. VAD + audioLevel + videoRepairRTTFromStats
    {
        let mut v = Vad::new();
        let (s1, c1) = v.update(60, base);
        let (s2, c2) = v.update(40, base.add(20 * MILLISECOND));
        let (s3, c3) = v.update(80, base.add(200 * MILLISECOND));
        let (s4, c4) = v.update(80, base.add(320 * MILLISECOND));
        out.push(format!("vad\t{s1}:{c1}\t{s2}:{c2}\t{s3}:{c3}\t{s4}:{c4}"));

        let mut p = mk_pkt(1, 1, 0, false, &[1]);
        p.header.set_extension(5, vec![0x80 | 33]).unwrap();
        let lvl = audio_level(&p, 5);
        let no_lvl = audio_level(&p, 6);
        out.push(format!(
            "audio_level\t{}:{}\t{}",
            lvl.is_some(),
            lvl.unwrap_or(0),
            no_lvl.is_some()
        ));

        let now_ms = (base.unix_nano() as f64) / (MILLISECOND as f64);
        let pair = IceCandidatePairSample {
            local_candidate_id: "lc1".to_owned(),
            remote_candidate_id: "rc1".to_owned(),
            succeeded: true,
            responses_received: 3,
            current_rtt_seconds: 0.045,
            last_response_ms: now_ms - 500.0,
        };
        let (rtt, _) = video_repair_rtt_from_stats(&pair, &pair, std::slice::from_ref(&pair), base);
        let mut stale_pair = pair;
        stale_pair.last_response_ms = now_ms - 15_000.0;
        let (rtt_stale, _) = video_repair_rtt_from_stats(
            &stale_pair,
            &stale_pair,
            std::slice::from_ref(&stale_pair),
            base,
        );
        out.push(format!("repair_rtt\t{rtt}\t{rtt_stale}"));
    }

    out
}

#[test]
fn golden() {
    let want_text = std::fs::read_to_string(GOLDEN).expect("read golden.txt");
    let want: Vec<&str> = want_text.lines().collect();
    let got = run_rust_golden();
    assert_eq!(
        got.len(),
        want.len(),
        "golden line count mismatch: got {}, want {}",
        got.len(),
        want.len()
    );
    for (idx, (g, w)) in got.iter().zip(want.iter()).enumerate() {
        assert_eq!(g, w, "golden mismatch on line {}", idx + 1);
    }
    println!("golden webrtc: {} lines", got.len());
}
