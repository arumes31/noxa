// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex, mpsc};
use std::time::{Duration, Instant};

use noxa_mediacc_gcc::{
    Acknowledgment, AdaptiveThreshold, DEFAULT_INITIAL_BITRATE, DelayStats, Error, Header,
    LeakyBucketPacer, MICROSECOND, MILLISECOND, NoOpPacer, Pacer, PacerError, PacketStatusChunk,
    RateCalculator, RtcpPacket, RtpHeaderExtension, RtpWriter, RtpWriterFn, SECOND, SendSideBwe,
    SendSideBweConfig, State, StreamInfo, TRANSPORT_CC_URI, Time, Timer, TransportLayerCc, Usage,
    header_marshal_size, wall_after_func, wall_now,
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

#[test]
fn test_on_target_bitrate_change_delivery_and_reentrancy_from_write_rtcp() {
    let now = Arc::new(Mutex::new(Time::from_unix(1000, 0)));
    let now_cb = Arc::clone(&now);
    let bwe = SendSideBwe::new(SendSideBweConfig {
        pacer: Some(Arc::new(NoOpPacer::new())),
        now: Some(Arc::new(move || *now_cb.lock().unwrap())),
        after_func: Some(Arc::new(wall_after_func)),
        ..SendSideBweConfig::default()
    });

    let notified = Arc::new(Mutex::new(Vec::new()));
    {
        let notified = Arc::clone(&notified);
        let bwe_cb = bwe.clone();
        bwe.on_target_bitrate_change(move |rate| {
            assert_eq!(bwe_cb.get_target_bitrate(), rate);
            let _ = bwe_cb.get_stats();
            assert!(!bwe_cb.is_closed());
            let mut rates = notified.lock().unwrap();
            rates.push(rate);
            if rates.len() == 2 {
                // Must not deadlock when closing re-entrantly from write_rtcp notification.
                bwe_cb.close().expect("re-entrant close");
            }
        });
    }

    let stream_info = StreamInfo {
        ssrc: 1,
        rtp_header_extensions: vec![RtpHeaderExtension {
            uri: TRANSPORT_CC_URI.to_string(),
            id: 1,
        }],
    };
    let writer = bwe.add_stream(
        &stream_info,
        Arc::new(RtpWriterFn(|header: &Header, payload: &[u8]| {
            Ok(header_marshal_size(header) + payload.len())
        })),
    );

    let payload = vec![0u8; 1460];
    for i in 0..=150_u16 {
        let hdr = twcc_header(1, i);
        writer.write(&hdr, &payload).expect("write");
        let mut guard = now.lock().unwrap();
        *guard = guard.add(10 * MILLISECOND);
    }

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
    bwe.write_rtcp(&[make_twcc(50, 50, 10)]).expect("rtcp 2");
    {
        let mut guard = now.lock().unwrap();
        *guard = guard.add(250 * MILLISECOND);
    }
    bwe.write_rtcp(&[make_twcc(100, 50, 20)]).expect("rtcp 3");

    let rates = notified.lock().unwrap();
    assert_eq!(
        rates.len(),
        2,
        "expected 2 bitrate notifications: {rates:?}"
    );
    assert!(rates[0] > DEFAULT_INITIAL_BITRATE);
    assert!(rates[1] > rates[0]);
    assert!(bwe.is_closed());
}

#[test]
fn test_on_target_bitrate_change_reentrancy_from_video_probe_and_timer() {
    struct ManualTimer(Arc<AtomicBool>);
    impl Timer for ManualTimer {
        fn stop(&self) -> bool {
            !self.0.swap(true, Ordering::SeqCst)
        }
    }

    type TimerEntry = (Arc<AtomicBool>, Box<dyn FnOnce() + Send + 'static>);
    let now = Arc::new(Mutex::new(Time::from_unix(2000, 0)));
    let scheduled: Arc<Mutex<Option<TimerEntry>>> = Arc::new(Mutex::new(None));

    let now_cb = Arc::clone(&now);
    let scheduled_cb = Arc::clone(&scheduled);
    let bwe = SendSideBwe::new(SendSideBweConfig {
        pacer: Some(Arc::new(NoOpPacer::new())),
        initial_bitrate: 2_000_000,
        max_bitrate: 12_000_000,
        now: Some(Arc::new(move || *now_cb.lock().unwrap())),
        after_func: Some(Arc::new(move |_d, f| {
            let stopped = Arc::new(AtomicBool::new(false));
            *scheduled_cb.lock().unwrap() = Some((Arc::clone(&stopped), f));
            Box::new(ManualTimer(stopped))
        })),
        ..SendSideBweConfig::default()
    });

    let events = Arc::new(Mutex::new(Vec::new()));
    {
        let events = Arc::clone(&events);
        let bwe_cb = bwe.clone();
        bwe.on_target_bitrate_change(move |rate| {
            assert_eq!(bwe_cb.get_target_bitrate(), rate);
            let _ = bwe_cb.get_stats();
            assert!(!bwe_cb.is_closed());
            assert!(!bwe_cb.start_video_probe(10_000_000));
            let mut log = events.lock().unwrap();
            log.push(rate);
            if log.len() == 2 {
                // Re-entrant close from probe expiry timer must not deadlock.
                bwe_cb.close().expect("close from timer callback");
            }
        });
    }

    assert!(bwe.start_video_probe(8_000_000));
    assert_eq!(*events.lock().unwrap(), vec![8_000_000]);

    // Advance past probe lifetime and fire the scheduled timer callback.
    {
        let mut guard = now.lock().unwrap();
        *guard = guard.add(SECOND);
    }
    let (stopped, cb) = scheduled
        .lock()
        .unwrap()
        .take()
        .expect("probe timer was scheduled");
    assert!(!stopped.load(Ordering::SeqCst));
    cb();

    assert_eq!(*events.lock().unwrap(), vec![8_000_000, 2_000_000]);
    assert!(bwe.is_closed());
}

#[test]
fn test_default_leaky_bucket_pacer_add_stream_drop_stops_worker_and_releases_refs() {
    let bwe = SendSideBwe::new(SendSideBweConfig {
        initial_bitrate: 10_000_000,
        ..SendSideBweConfig::default()
    });
    let sentinel = Arc::new(());
    let weak_sentinel = Arc::downgrade(&sentinel);
    let (tx, rx) = mpsc::channel();
    let pacer = bwe.add_stream(
        &StreamInfo {
            ssrc: 11,
            rtp_header_extensions: vec![],
        },
        Arc::new(RtpWriterFn(move |header: &Header, payload: &[u8]| {
            let _keep = &sentinel;
            let _ = tx.send(header.sequence_number);
            Ok(header_marshal_size(header) + payload.len())
        })),
    );
    let weak_pacer = Arc::downgrade(&pacer);

    let hdr = Header {
        ssrc: 11,
        sequence_number: 9,
        ..Header::default()
    };
    pacer.write(&hdr, &[1, 2, 3, 4]).expect("write");
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("default pacer did not forward packet"),
        9
    );

    drop(pacer);
    drop(bwe);

    assert!(
        weak_pacer.upgrade().is_none(),
        "default LeakyBucketPacer was not dropped (reference cycle?)"
    );
    assert!(
        weak_sentinel.upgrade().is_none(),
        "stream writer closure was not dropped"
    );
}

#[test]
fn test_close_does_not_deadlock_when_pacer_writer_calls_bwe_methods() {
    let bwe = SendSideBwe::new(SendSideBweConfig {
        initial_bitrate: 10_000_000,
        ..SendSideBweConfig::default()
    });
    let (entered_tx, entered_rx) = mpsc::channel();
    let (proceed_tx, proceed_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let proceed_rx = Mutex::new(proceed_rx);
    let bwe_writer = bwe.clone();

    let pacer = bwe.add_stream(
        &StreamInfo {
            ssrc: 22,
            rtp_header_extensions: vec![],
        },
        Arc::new(RtpWriterFn(move |header: &Header, payload: &[u8]| {
            let _ = entered_tx.send(());
            let _ = proceed_rx.lock().unwrap().recv();
            let closed = bwe_writer.is_closed();
            let rtcp_res = bwe_writer.write_rtcp(&[RtcpPacket::Other]);
            let probe_res = bwe_writer.start_video_probe(20_000_000);
            let _ = result_tx.send((closed, rtcp_res, probe_res));
            Ok(header_marshal_size(header) + payload.len())
        })),
    );

    let hdr = Header {
        ssrc: 22,
        sequence_number: 1,
        ..Header::default()
    };
    pacer.write(&hdr, &[0u8; 64]).expect("pacer write");
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("pacer worker did not invoke writer");

    let bwe_close = bwe.clone();
    let close_thread = std::thread::spawn(move || bwe_close.close());

    // Wait until close() has flipped closed=true and released the write lock
    // before joining the pacer worker.
    let deadline = Instant::now() + Duration::from_secs(2);
    while !bwe.is_closed() {
        assert!(
            Instant::now() < deadline,
            "close() held closed lock while waiting on pacer worker"
        );
        std::thread::sleep(Duration::from_millis(1));
    }

    proceed_tx.send(()).expect("unblock writer");
    let (closed, rtcp_res, probe_res) = result_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("writer deadlocked calling SendSideBwe methods during close");
    assert!(closed);
    assert_eq!(rtcp_res, Err(Error::Closed));
    assert!(!probe_res);
    close_thread.join().expect("close thread").expect("close");
}

#[test]
fn test_extreme_inputs_do_not_overflow_or_panic() {
    for init in [i64::MIN, i64::MAX, 10 * MILLISECOND] {
        let mut at = AdaptiveThreshold::with_initial_threshold(init);
        for est in [i64::MAX, i64::MIN, i64::MAX, i64::MIN] {
            let _ = at.compare(est, 0);
        }
    }

    let mut rc = RateCalculator::new(500 * MILLISECOND);
    let t0 = Time::from_unix(1000, 0);
    let mut rates = Vec::new();
    rc.add(
        &[
            Acknowledgment {
                size: i64::MAX / 4,
                arrival: t0,
                ..Acknowledgment::default()
            },
            Acknowledgment {
                size: i64::MAX / 4,
                arrival: t0.add(100 * MILLISECOND),
                ..Acknowledgment::default()
            },
        ],
        |r| rates.push(r),
    );
    assert_eq!(rates.len(), 2);

    let fired = Arc::new(AtomicBool::new(false));
    let fired_cb = Arc::clone(&fired);
    let timer = wall_after_func(
        i64::MAX,
        Box::new(move || {
            fired_cb.store(true, Ordering::SeqCst);
        }),
    );
    assert!(timer.stop());
    assert!(!fired.load(Ordering::SeqCst));
}
