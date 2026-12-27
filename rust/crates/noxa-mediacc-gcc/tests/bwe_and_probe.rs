// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::{Duration, Instant};

use noxa_mediacc_gcc::{
    Acknowledgment, DEFAULT_INITIAL_BITRATE, DelayStats, Error, Header, LeakyBucketPacer,
    MICROSECOND, MILLISECOND, NoOpPacer, Pacer, PacerError, PacketStatusChunk, RtcpPacket,
    RtpHeaderExtension, RtpWriter, RtpWriterFn, SECOND, SendSideBwe, SendSideBweConfig, State,
    StreamInfo, TRANSPORT_CC_URI, Time, TransportLayerCc, Usage, header_marshal_size, wall_now,
};

fn twcc_header(ssrc: u32, seq: u16) -> Header {
    Header {
        sequence_number: seq,
        ssrc,
        extension: true,
        extension_profile: 0xBEDE,
        extensions: vec![(1, seq.to_be_bytes().to_vec())],
        ..Header::default()
    }
}

// --- leaky_bucket_pacer_test.go ---

#[test]
fn test_leaky_bucket_pacer_forwards_oversized_payload() {
    let pacer = LeakyBucketPacer::new(10_000_000);
    let (tx, rx) = mpsc::channel();
    pacer.add_stream(
        1,
        Arc::new(RtpWriterFn(move |header: &Header, payload: &[u8]| {
            let _ = tx.send(payload.to_vec());
            Ok(header_marshal_size(header) + payload.len())
        })),
    );
    let payload = vec![0xab_u8; 2000];
    let hdr = Header {
        ssrc: 1,
        ..Header::default()
    };
    pacer.write(&hdr, &payload).expect("pacer write");
    let sent = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("payload was not forwarded");
    assert_eq!(sent, payload);
    pacer.close().expect("close");
}

// --- noop_pacer_test.go ---

#[test]
fn test_noop_pacer_forwards_and_errors_on_unknown_ssrc() {
    let pacer = NoOpPacer::new();
    let hdr = Header {
        ssrc: 42,
        ..Header::default()
    };
    assert_eq!(
        pacer.write(&hdr, &[1, 2, 3]),
        Err(PacerError::UnknownStream(42))
    );
    pacer.add_stream(
        42,
        Arc::new(RtpWriterFn(|h: &Header, p: &[u8]| {
            Ok(header_marshal_size(h) + p.len())
        })),
    );
    assert_eq!(pacer.write(&hdr, &[1, 2, 3]), Ok(15));
    pacer.set_target_bitrate(1_000_000);
    pacer.close().expect("close");
}

// --- send_side_bwe_test.go ---

#[test]
fn test_send_side_bwe() {
    let now = Arc::new(Mutex::new(Time::from_unix(1000, 0)));
    let now_cb = Arc::clone(&now);
    let bwe = SendSideBwe::new(SendSideBweConfig {
        pacer: Some(Arc::new(NoOpPacer::new())),
        now: Some(Arc::new(move || *now_cb.lock().unwrap())),
        after_func: Some(Arc::new(noxa_mediacc_gcc::wall_after_func)),
        ..SendSideBweConfig::default()
    });
    assert_eq!(bwe.get_target_bitrate(), DEFAULT_INITIAL_BITRATE);
    let initial_stats = bwe.get_stats();
    assert_eq!(initial_stats.usage, Usage::Over);
    assert_eq!(initial_stats.state, State::Increase);

    let stream_info = StreamInfo {
        ssrc: 1,
        rtp_header_extensions: vec![RtpHeaderExtension {
            uri: TRANSPORT_CC_URI.to_string(),
            id: 1,
        }],
    };
    let sent_seqs = Arc::new(Mutex::new(Vec::new()));
    let sent_seqs_cb = Arc::clone(&sent_seqs);
    let writer = bwe.add_stream(
        &stream_info,
        Arc::new(RtpWriterFn(move |header: &Header, payload: &[u8]| {
            sent_seqs_cb.lock().unwrap().push(header.sequence_number);
            Ok(header_marshal_size(header) + payload.len())
        })),
    );

    let payload = vec![0u8; 1460];
    for i in 0..=100_u16 {
        let hdr = twcc_header(1, i);
        writer.write(&hdr, &payload).expect("write");
        let mut guard = now.lock().unwrap();
        *guard = guard.add(10 * MILLISECOND);
    }

    // Deliver two clean TWCC reports spaced 10ms apart per packet with zero loss.
    let make_twcc = |base_seq: u16, count: u16, ref_time: u32| -> RtcpPacket {
        RtcpPacket::TransportLayerCc(TransportLayerCc {
            base_sequence_number: base_seq,
            packet_status_count: count,
            reference_time: ref_time,
            packet_chunks: vec![PacketStatusChunk::RunLength {
                packet_status_symbol: 1,
                run_length: count,
            }],
            recv_deltas: vec![Some(10_000); usize::from(count)],
        })
    };
    bwe.write_rtcp(&[make_twcc(0, 50, 1)]).expect("rtcp 1");
    {
        let mut guard = now.lock().unwrap();
        *guard = guard.add(250 * MILLISECOND);
    }
    bwe.write_rtcp(&[make_twcc(50, 51, 10)]).expect("rtcp 2");

    assert!(
        bwe.get_target_bitrate() > DEFAULT_INITIAL_BITRATE,
        "bitrate={}",
        bwe.get_target_bitrate()
    );
    bwe.close().expect("close");
}

#[test]
fn test_send_side_bwe_error_on_write_rtcp_at_closed_state() {
    let bwe = SendSideBwe::new(SendSideBweConfig::default());
    let pkts = [RtcpPacket::TransportLayerCc(TransportLayerCc::default())];
    bwe.write_rtcp(&pkts).expect("open write_rtcp");
    assert!(!bwe.is_closed());
    bwe.close().expect("close");
    assert_eq!(bwe.write_rtcp(&pkts), Err(Error::Closed));
    assert!(bwe.is_closed());
}

// --- video_probe_test.go ---

fn video_probe_estimator() -> SendSideBwe {
    SendSideBwe::new(SendSideBweConfig {
        pacer: Some(Arc::new(NoOpPacer::new())),
        initial_bitrate: 2_000_000,
        max_bitrate: 12_000_000,
        ..SendSideBweConfig::default()
    })
}

fn probe_acknowledgements(start: Time) -> Vec<Acknowledgment> {
    (0..601_i64)
        .map(|i| Acknowledgment {
            sequence_number: i as u16,
            size: 1000,
            departure: start.add(10 * MILLISECOND + i * MILLISECOND),
            arrival: Time::from_unix(100, 0).add(i * MILLISECOND),
            ..Acknowledgment::default()
        })
        .collect()
}

#[test]
fn test_video_probe_is_one_shot_and_expires_without_feedback() {
    let e = video_probe_estimator();
    assert!(e.start_video_probe(50_000_000));
    assert_eq!(e.get_target_bitrate(), 12_000_000);
    assert!(!e.start_video_probe(9_000_000));

    let deadline = Instant::now() + Duration::from_secs(2);
    while e.get_target_bitrate() != 2_000_000 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(e.get_target_bitrate(), 2_000_000);
    assert!(!e.start_video_probe(10_000_000));
    e.close().expect("close");
}

#[test]
fn test_video_probe_unknown_demand_consumes_attempt_without_raising() {
    for demand in [0, -1, 1_000_000] {
        let e = video_probe_estimator();
        assert!(!e.start_video_probe(demand));
        assert!(!e.start_video_probe(10_000_000));
        assert_eq!(e.get_target_bitrate(), 2_000_000);
        e.close().expect("close");
    }
}

#[test]
fn test_video_probe_requires_fresh_sustained_unique_acknowledgements() {
    type Alter = fn(Vec<Acknowledgment>, Time) -> Vec<Acknowledgment>;
    let cases: [(&str, Alter, bool); 5] = [
        ("measured capacity", |acks, _| acks, true),
        (
            "compressed arrival burst",
            |mut acks, _| {
                let first = acks[0].arrival;
                for (i, ack) in acks.iter_mut().enumerate() {
                    ack.arrival = first.add((i as i64) * MICROSECOND);
                }
                acks
            },
            false,
        ),
        (
            "less than meaningful span",
            |mut acks, _| {
                acks.truncate(100);
                acks
            },
            false,
        ),
        (
            "old history",
            |mut acks, _| {
                for ack in &mut acks {
                    ack.departure = ack.departure.add(-SECOND);
                }
                acks
            },
            false,
        ),
        (
            "duplicate report",
            |mut acks, _| {
                let first = acks[0];
                acks.fill(first);
                acks
            },
            false,
        ),
    ];

    for (name, alter, promote) in cases {
        let e = video_probe_estimator();
        assert!(e.start_video_probe(10_000_000), "case {name}");
        let start = e.probe_started().expect("probe started");
        let acks = alter(probe_acknowledgements(start), start);
        e.observe_video_probe(&acks, start.add(800 * MILLISECOND));
        // Repeated feedback must not inflate measured throughput.
        e.observe_video_probe(&acks, start.add(850 * MILLISECOND));
        e.finish_video_probe(start.add(SECOND));
        let got = e.get_target_bitrate();
        if promote {
            assert_eq!(got, 8_000_000, "case {name}");
            e.on_delay_update(DelayStats {
                generation: e.controller_generation(),
                target_bitrate: 6_000_000,
                usage: Usage::Over,
                state: State::Decrease,
                ..DelayStats::default()
            });
            assert!(e.get_target_bitrate() <= 6_000_000, "case {name}");
        } else {
            assert_eq!(got, 2_000_000, "case {name}");
        }
        e.close().expect("close");
    }
}

#[test]
fn test_video_probe_aborts_on_loss_or_delay_decrease() {
    for loss in [false, true] {
        let e = video_probe_estimator();
        assert!(e.start_video_probe(10_000_000));
        if loss {
            e.loss_controller().update_loss_estimate(&[
                Acknowledgment::default(),
                Acknowledgment::default(),
                Acknowledgment {
                    arrival: wall_now(),
                    ..Acknowledgment::default()
                },
            ]);
            e.observe_video_probe(&[], wall_now());
        } else {
            e.on_delay_update(DelayStats {
                generation: e.controller_generation(),
                target_bitrate: 8_500_000,
                usage: Usage::Over,
                state: State::Decrease,
                ..DelayStats::default()
            });
        }
        assert!(e.get_target_bitrate() <= 2_000_000);
        assert!(!e.start_video_probe(10_000_000));
        e.close().expect("close");
    }
}

#[test]
fn test_video_probe_aborts_through_rtcp_feedback() {
    let e = video_probe_estimator();
    assert!(e.start_video_probe(8_000_000));
    for sequence in 0..3_u16 {
        let header = twcc_header(123, sequence);
        e.on_sent(wall_now(), &header, 1000, Some(1))
            .expect("on_sent");
    }
    let feedback = RtcpPacket::TransportLayerCc(TransportLayerCc {
        base_sequence_number: 0,
        packet_status_count: 3,
        reference_time: 1,
        packet_chunks: vec![PacketStatusChunk::RunLength {
            packet_status_symbol: 0,
            run_length: 3,
        }],
        recv_deltas: vec![],
    });
    e.write_rtcp(&[feedback]).expect("write_rtcp");
    assert_eq!(e.get_target_bitrate(), 2_000_000);
    e.close().expect("close");
}

#[test]
fn test_video_probe_rejects_blocked_old_controller_callback() {
    let e = video_probe_estimator();
    let controller = Arc::clone(e.delay_controller().rate_controller());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));

    type DelayStatsCb = Arc<dyn Fn(DelayStats) + Send + Sync>;
    let prev_slot: Arc<Mutex<Option<DelayStatsCb>>> = Arc::new(Mutex::new(None));
    let prev_cb = Arc::clone(&prev_slot);
    let entered_tx = Mutex::new(Some(entered_tx));
    let prev = controller.replace_ds_writer(Arc::new(move |stats| {
        if let Some(tx) = entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let _ = release_rx.lock().unwrap().recv();
        if let Some(w) = prev_cb.lock().unwrap().as_ref() {
            w(stats);
        }
    }));
    *prev_slot.lock().unwrap() = Some(prev);

    controller.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });

    let controller_bg = Arc::clone(&controller);
    let handle = std::thread::spawn(move || {
        controller_bg.on_delay_stats(DelayStats {
            usage: Usage::Over,
            ..DelayStats::default()
        });
    });

    entered_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("controller did not reach blocked callback");
    assert!(e.start_video_probe(8_000_000));
    let _ = release_tx.send(());
    handle.join().expect("callback thread");

    assert_eq!(e.get_target_bitrate(), 8_000_000);

    let start = e.probe_started().expect("probe started");
    let generation = e.controller_generation();
    e.observe_video_probe(&probe_acknowledgements(start), start.add(800 * MILLISECOND));
    e.finish_video_probe(start.add(SECOND));
    e.on_delay_update(DelayStats {
        generation,
        target_bitrate: 1_000_000,
        state: State::Decrease,
        ..DelayStats::default()
    });
    assert_eq!(e.get_target_bitrate(), 8_000_000);
    e.close().expect("close");
}

#[test]
fn test_video_probe_concurrent_controller_state_and_close() {
    let e = SendSideBwe::new(SendSideBweConfig {
        pacer: Some(Arc::new(NoOpPacer::new())),
        initial_bitrate: 2_000_000,
        ..SendSideBweConfig::default()
    });
    assert!(e.start_video_probe(8_000_000));
    let start = e.probe_started().expect("probe started");
    let barrier = Arc::new(Barrier::new(4));

    let t1 = {
        let e = e.clone();
        let b = Arc::clone(&barrier);
        std::thread::spawn(move || {
            b.wait();
            for _ in 0..100 {
                e.start_video_probe(8_000_000);
                let _ = e.get_stats();
            }
        })
    };
    let t2 = {
        let e = e.clone();
        let b = Arc::clone(&barrier);
        std::thread::spawn(move || {
            b.wait();
            for _ in 0..100 {
                let rc = e.delay_controller().rate_controller();
                rc.on_received_rate(3_000_000);
                rc.on_delay_stats(DelayStats {
                    usage: Usage::Normal,
                    ..DelayStats::default()
                });
            }
        })
    };
    let t3 = {
        let e = e.clone();
        let b = Arc::clone(&barrier);
        std::thread::spawn(move || {
            b.wait();
            e.finish_video_probe(start.add(SECOND));
        })
    };
    let t4 = {
        let e = e.clone();
        let b = Arc::clone(&barrier);
        std::thread::spawn(move || {
            b.wait();
            e.close()
        })
    };

    t1.join().unwrap();
    t2.join().unwrap();
    t3.join().unwrap();
    t4.join().unwrap().expect("close");
    assert!(!e.start_video_probe(10_000_000));
}
