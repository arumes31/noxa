// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use noxa_mediacc_gcc::{
    Acknowledgment, DelayController, DelayControllerConfig, DelayStats, ExponentialMovingAverage,
    LossBasedBwe, MAX_RATE_HISTORY_PACKETS, MILLISECOND, RateCalculator, RateController, SECOND,
    State, Time, USAGE_FLOOR_BACKOFF_RESET, USAGE_FLOOR_MAX_HOLDOFF, Usage, wall_clock, wall_now,
};

fn mock_clock(t: &Arc<Mutex<Time>>) -> Arc<dyn Fn() -> Time + Send + Sync> {
    let t = Arc::clone(t);
    Arc::new(move || *t.lock().unwrap())
}

fn advance_time(t: &Arc<Mutex<Time>>, delta: i64) -> Time {
    let mut guard = t.lock().unwrap();
    *guard = guard.add(delta);
    *guard
}

// --- rate_calculator_test.go ---

fn ack_stream(length: usize, size: i64, interval: i64) -> Vec<Acknowledgment> {
    let mut t0 = wall_now();
    (0..length)
        .map(|_| {
            let ack = Acknowledgment {
                size,
                arrival: t0,
                ..Acknowledgment::default()
            };
            t0 = t0.add(interval);
            ack
        })
        .collect()
}

#[test]
fn test_rate_calculator() {
    let t0 = wall_now();
    let cases: [(&str, Vec<Acknowledgment>, Vec<i64>); 8] = [
        (
            "sameArrivalRetainsEstimateUntilTimeAdvances",
            vec![
                Acknowledgment {
                    size: 125,
                    arrival: t0,
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 125,
                    arrival: t0,
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 125,
                    arrival: t0.add(100 * MILLISECOND),
                    ..Acknowledgment::default()
                },
            ],
            vec![1000, 30_000],
        ),
        (
            "idleWindowUsesTheMeasuredPacketGap",
            vec![
                Acknowledgment {
                    size: 125,
                    arrival: t0,
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 125,
                    arrival: t0.add(SECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 125,
                    arrival: t0.add(1100 * MILLISECOND),
                    ..Acknowledgment::default()
                },
            ],
            vec![1000, 1000, 20_000],
        ),
        (
            "reorderedArrivalCannotMoveIdleGapBackward",
            vec![
                Acknowledgment {
                    size: 1200,
                    arrival: t0,
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 1200,
                    arrival: t0.add(-SECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 1200,
                    arrival: t0.add(600 * MILLISECOND),
                    ..Acknowledgment::default()
                },
            ],
            vec![9600, 16_000],
        ),
        ("emptyCreatesNoRate", vec![], vec![]),
        (
            "ignoresZeroArrivalTimes",
            vec![Acknowledgment::default()],
            vec![],
        ),
        (
            "singleAckCreatesRate",
            vec![Acknowledgment {
                size: 1000,
                arrival: t0,
                ..Acknowledgment::default()
            }],
            vec![8000],
        ),
        (
            "twoAcksCalculateCorrectRates",
            vec![
                Acknowledgment {
                    size: 125,
                    arrival: t0,
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    size: 125,
                    arrival: t0.add(100 * MILLISECOND),
                    ..Acknowledgment::default()
                },
            ],
            vec![1000, 20_000],
        ),
        (
            "steadyACKsCalculateCorrectRates",
            ack_stream(10, 1200, 100 * MILLISECOND),
            vec![
                9_600, 192_000, 144_000, 128_000, 120_000, 115_200, 115_200, 115_200, 115_200,
                115_200,
            ],
        ),
    ];

    for (name, acks, expected) in cases {
        let mut rc = RateCalculator::new(500 * MILLISECOND);
        let mut received = Vec::new();
        rc.add(&acks, |rate| received.push(rate));
        assert_eq!(received, expected, "case {name}");
    }
}

#[test]
fn test_rate_calculator_bounds_history_for_equal_arrivals() {
    let mut c = RateCalculator::new(500 * MILLISECOND);
    let base = Time::from_unix(1000, 0);
    let acks: Vec<Acknowledgment> = (0..(3 * MAX_RATE_HISTORY_PACKETS))
        .map(|i| Acknowledgment {
            sequence_number: i as u16,
            size: 1200,
            departure: base,
            arrival: base,
            ..Acknowledgment::default()
        })
        .collect();
    c.add(&acks, |_| {});
    c.add(&acks, |_| {});
    assert_eq!(c.history_len(), MAX_RATE_HISTORY_PACKETS);
    assert_eq!(c.sum(), (MAX_RATE_HISTORY_PACKETS as i64) * 1200);
}

// --- rate_controller_test.go ---

#[test]
fn test_additive_increase_cannot_lower_target_for_sparse_media() {
    let now = Arc::new(Mutex::new(wall_now()));
    let c = RateController::new(
        mock_clock(&now),
        130_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    let cur = *now.lock().unwrap();
    c.on_received_rate(34_000);
    c.set_latest_decrease_rate(ExponentialMovingAverage {
        average: 34_000.0,
        variance: 0.0,
        std_deviation: 1000.0,
    });
    c.set_last_update(cur.add(-SECOND));
    assert_eq!(c.increase(cur), c.target());

    c.on_received_rate(88_000);
    c.set_latest_decrease_rate(ExponentialMovingAverage {
        average: 88_000.0,
        variance: 0.0,
        std_deviation: 1000.0,
    });
    c.set_last_update(cur.add(-SECOND));
    assert_eq!(c.increase(cur), 132_000);

    c.on_received_rate(34_000);
    assert_eq!(c.decrease(), 110_500);
}

#[test]
fn test_delay_controller_retains_decrease_state_and_uses_its_clock() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        100_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.on_received_rate(100_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    advance_time(&now, SECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    let decreased = c.target();
    advance_time(&now, SECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert_eq!(c.state(), State::Hold);
    assert_eq!(c.target(), decreased);

    advance_time(&now, SECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert_eq!(c.state(), State::Increase);
    assert_eq!(c.last_update(), *now.lock().unwrap());
}

#[test]
fn test_overuse_cannot_increase_target() {
    let c = RateController::new(wall_clock(), 100_000, 5000, 50_000_000, Arc::new(|_| {}));
    c.on_received_rate(200_000);
    assert!(c.decrease() <= c.target());
}

#[test]
fn test_multiplicative_increase_holds_unmeasured_capacity() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        1_500_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    let cur = *now.lock().unwrap();
    c.on_received_rate(50_000);
    c.set_last_update(cur.add(-SECOND));
    assert_eq!(c.increase(cur), 1_500_000);
    c.on_received_rate(1_100_000);
    assert_eq!(c.increase(cur.add(SECOND)), 1_620_000);
}

#[test]
fn test_backoff_waits_for_high_rtt_and_uses_effective_paced_rate() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        1_500_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.set_paced_bitrate(200_000);
    c.update_rtt(800 * MILLISECOND);
    c.on_received_rate(50_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 170_000);

    advance_time(&now, 799 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 170_000);

    advance_time(&now, MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 144_500);

    for _ in 0..100 {
        advance_time(&now, SECOND);
        c.on_received_rate(c.target() / 2);
        c.on_delay_stats(DelayStats {
            usage: Usage::Over,
            ..DelayStats::default()
        });
    }
    assert_eq!(c.target(), 5000);
}

#[test]
fn test_loss_limited_feedback_does_not_erase_recovery_between_loss_updates() {
    let start = Time::from_unix(100, 0);
    let now = Arc::new(Mutex::new(start));
    let paced = Arc::new(Mutex::new(100_000_i64));
    let c_slot: Arc<Mutex<Option<Arc<RateController>>>> = Arc::new(Mutex::new(None));

    let now_cb = Arc::clone(&now);
    let paced_cb = Arc::clone(&paced);
    let c_slot_cb = Arc::clone(&c_slot);
    let c = Arc::new(RateController::new(
        mock_clock(&now),
        100_000,
        5000,
        50_000_000,
        Arc::new(move |ds| {
            let mut p = paced_cb.lock().unwrap();
            if now_cb.lock().unwrap().sub(start) % (200 * MILLISECOND) == 0 {
                *p = ((*p as f64) * 1.05) as i64;
            }
            *p = (*p).min(ds.target_bitrate);
            if let Some(rc) = c_slot_cb.lock().unwrap().as_ref() {
                rc.set_paced_bitrate(*p);
            }
        }),
    ));
    *c_slot.lock().unwrap() = Some(Arc::clone(&c));

    c.set_last_update(start);
    c.on_received_rate(100_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    for _ in 0..100 {
        advance_time(&now, 10 * MILLISECOND);
        c.on_delay_stats(DelayStats {
            usage: Usage::Normal,
            ..DelayStats::default()
        });
    }
    let final_paced = *paced.lock().unwrap();
    assert!(
        (107_000..=108_000).contains(&final_paced),
        "paced={final_paced}"
    );
}

#[test]
fn test_delay_backoff_does_not_pin_an_already_loss_limited_pacer() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        600_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.set_paced_bitrate(100_000);
    c.on_received_rate(180_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 600_000);

    advance_time(&now, SECOND);
    c.on_received_rate(50_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 85_000);
}

#[test]
fn test_pacing_gain_does_not_mask_genuine_queue_growth() {
    let c = RateController::new(wall_clock(), 100_000, 5000, 50_000_000, Arc::new(|_| {}));
    c.on_received_rate(130_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 85_000);
}

#[test]
fn test_loss_limited_overuse_cannot_suppress_backoff_indefinitely() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        600_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.set_paced_bitrate(100_000);
    c.update_rtt(500 * MILLISECOND);
    c.on_received_rate(125_000);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    advance_time(&now, 500 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 85_000);
}

#[test]
fn test_sparse_feedback_cannot_keep_loss_recovery_guard_alive() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        600_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.set_paced_bitrate(100_000);
    let mut rates = RateCalculator::new(500 * MILLISECOND);
    let t0 = *now.lock().unwrap();
    rates.add(
        &[
            Acknowledgment {
                size: 1200,
                arrival: t0,
                ..Acknowledgment::default()
            },
            Acknowledgment {
                size: 1200,
                arrival: t0.add(50 * MILLISECOND),
                ..Acknowledgment::default()
            },
        ],
        |r| c.on_received_rate(r),
    );
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    for _ in 0..3 {
        let next = advance_time(&now, SECOND);
        rates.add(
            &[Acknowledgment {
                size: 1200,
                arrival: next,
                ..Acknowledgment::default()
            }],
            |r| c.on_received_rate(r),
        );
        c.on_delay_stats(DelayStats {
            usage: Usage::Over,
            ..DelayStats::default()
        });
    }
    assert!(c.target() < 100_000);
}

#[test]
fn test_rate_controller_run() {
    let t0 = Arc::new(Mutex::new(Time::default()));
    let mock_now = {
        let t0 = Arc::clone(&t0);
        Arc::new(move || {
            let mut guard = t0.lock().unwrap();
            *guard = guard.add(100 * MILLISECOND);
            *guard
        })
    };

    // empty case
    let received_empty = Arc::new(Mutex::new(Vec::new()));
    let rc_empty = RateController::new(
        Arc::clone(&mock_now) as _,
        100_000,
        1_000,
        50_000_000,
        Arc::new({
            let out = Arc::clone(&received_empty);
            move |ds| out.lock().unwrap().push(ds)
        }),
    );
    rc_empty.on_received_rate(100_000);
    rc_empty.update_rtt(300 * MILLISECOND);
    assert!(received_empty.lock().unwrap().is_empty());

    // increasesForElapsedMockTime
    let received = Arc::new(Mutex::new(Vec::new()));
    let dc = RateController::new(
        mock_now,
        100_000,
        1_000,
        50_000_000,
        Arc::new({
            let out = Arc::clone(&received);
            move |ds| out.lock().unwrap().push(ds)
        }),
    );
    dc.on_received_rate(100_000);
    dc.update_rtt(300 * MILLISECOND);
    for usage in [Usage::Normal, Usage::Normal] {
        dc.on_delay_stats(DelayStats {
            usage,
            ..DelayStats::default()
        });
    }
    assert_eq!(
        received.lock().unwrap()[0],
        DelayStats {
            usage: Usage::Normal,
            state: State::Increase,
            target_bitrate: 101_551,
            ..DelayStats::default()
        }
    );
}

#[test]
fn test_congestion_backoff_is_bounded_and_waits_for_feedback() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = RateController::new(
        mock_clock(&now),
        1_500_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.on_received_rate(50_000);
    c.update_rtt(100 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 1_275_000);
    for _ in 0..30 {
        c.on_delay_stats(DelayStats {
            usage: Usage::Over,
            ..DelayStats::default()
        });
    }
    assert_eq!(c.target(), 1_275_000);
    for _ in 0..30 {
        advance_time(&now, 200 * MILLISECOND);
        c.on_delay_stats(DelayStats {
            usage: Usage::Over,
            ..DelayStats::default()
        });
    }
    assert!(c.target() < 50_000);
}

// --- delay_feedback_test.go ---

#[test]
fn test_delay_feedback_uses_current_batch_once() {
    let base = Time::from_unix(100, 0);
    let controller = Arc::new(DelayController::new(DelayControllerConfig {
        now: Some(Arc::new(move || base)),
        initial_bitrate: 1_500_000,
        min_bitrate: 5000,
        max_bitrate: 50_000_000,
    }));
    let updates = Arc::new(Mutex::new(Vec::new()));
    let decision_rate = Arc::new(AtomicI64::new(0));
    {
        let updates = Arc::clone(&updates);
        let decision_rate = Arc::clone(&decision_rate);
        let rc = Arc::clone(controller.rate_controller());
        controller.on_update(move |ds| {
            updates.lock().unwrap().push(ds);
            decision_rate.store(rc.latest_received_rate(), Ordering::SeqCst);
        });
    }
    let acks: Vec<Acknowledgment> = (0..60)
        .map(|i| Acknowledgment {
            size: 1200,
            departure: base.add(i * 10 * MILLISECOND),
            arrival: base.add(SECOND + i * 15 * MILLISECOND),
            ..Acknowledgment::default()
        })
        .collect();
    controller.update_delay_estimate(&acks[..3]);
    controller.update_delay_estimate(&acks[3..]);
    controller.close();

    assert_eq!(updates.lock().unwrap().len(), 1);
    let received = ((34 * 1200 * 8) as f64 / 0.495) as i64;
    assert_eq!(decision_rate.load(Ordering::SeqCst), received);
}

#[test]
fn test_delay_feedback_resets_timing_after_timeout() {
    let base = Time::from_unix(100, 0);
    let elapsed = Arc::new(AtomicI64::new(0));
    let elapsed_clock = Arc::clone(&elapsed);
    let controller = DelayController::new(DelayControllerConfig {
        now: Some(Arc::new(move || {
            base.add(elapsed_clock.load(Ordering::SeqCst))
        })),
        initial_bitrate: 1_500_000,
        min_bitrate: 5000,
        max_bitrate: 50_000_000,
    });
    let updates = Arc::new(Mutex::new(Vec::new()));
    {
        let updates = Arc::clone(&updates);
        controller.on_update(move |ds| updates.lock().unwrap().push(ds));
    }
    let batch = |first: i64, count: i64, delay: i64| -> Vec<Acknowledgment> {
        (0..count)
            .map(|i| {
                let sent = base.add((first + i) * 20 * MILLISECOND);
                Acknowledgment {
                    size: 1200,
                    departure: sent,
                    arrival: sent.add(delay),
                    ..Acknowledgment::default()
                }
            })
            .collect()
    };

    controller.update_delay_estimate(&batch(0, 60, 50 * MILLISECOND));
    controller.update_delay_estimate(&[]);
    elapsed.store(5 * SECOND, Ordering::SeqCst);
    controller.update_delay_estimate(&[Acknowledgment {
        departure: base,
        size: 1200,
        ..Acknowledgment::default()
    }]);
    controller.update_delay_estimate(&[]);
    elapsed.store(6 * SECOND, Ordering::SeqCst);
    controller.update_delay_estimate(&batch(60, 5, 5 * SECOND));
    controller.update_delay_estimate(&[]);
    elapsed.store(6100 * MILLISECOND, Ordering::SeqCst);
    let mut congestion = batch(65, 60, 5 * SECOND);
    for (i, ack) in congestion.iter_mut().enumerate() {
        ack.arrival = ack.arrival.add((i as i64) * 5 * MILLISECOND);
    }
    controller.update_delay_estimate(&congestion);
    controller.close();

    let updates = updates.lock().unwrap();
    assert_eq!(updates.len(), 2);
    assert_eq!(updates[0].estimate, 0);
    assert_eq!(updates[0].usage, Usage::Normal);
    assert!(updates[0].target_bitrate >= 1_500_000);

    assert_eq!(updates[1].usage, Usage::Over);
    assert!(updates[1].target_bitrate < 1_500_000);
}

// --- usage_floor_test.go ---

fn floor_controller(now: &Arc<Mutex<Time>>) -> RateController {
    let c = RateController::new(
        mock_clock(now),
        2_000_000,
        5000,
        50_000_000,
        Arc::new(|_| {}),
    );
    c.update_rtt(40 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    c
}

#[test]
fn test_usage_floor_restores_clean_delivered_throughput() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = floor_controller(&now);
    c.on_received_rate(3_000_000);
    c.on_delivery_ratio(1.0);
    c.set_last_update(*now.lock().unwrap());
    advance_time(&now, 50 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 3_000_000);
}

#[test]
fn test_usage_floor_waits_for_clean_holdoff_after_overuse() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = floor_controller(&now);
    c.on_received_rate(2_000_000);
    c.on_delivery_ratio(1.0);
    advance_time(&now, SECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Over,
        ..DelayStats::default()
    });
    let decreased = c.target();
    assert!(decreased < 2_000_000);

    c.on_received_rate(3_000_000);
    advance_time(&now, 100 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    advance_time(&now, 100 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert!(c.target() <= decreased + decreased / 10);

    advance_time(&now, SECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert_eq!(c.target(), 3_000_000);
}

#[test]
fn test_usage_floor_requires_path_to_keep_pace_with_sender() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = floor_controller(&now);
    c.on_received_rate(3_000_000);
    c.on_delivery_ratio(0.8);
    c.set_last_update(*now.lock().unwrap());
    advance_time(&now, 50 * MILLISECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert!(c.target() < 3_000_000);
}

#[test]
fn test_usage_floor_backs_off_when_raises_end_in_congestion() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let c = floor_controller(&now);
    c.on_delivery_ratio(1.0);
    let mut holdoffs = Vec::new();
    for _ in 0..5 {
        c.on_received_rate(c.target() * 3 / 2);
        let h = c.usage_floor_holdoff();
        advance_time(&now, h);
        c.on_delay_stats(DelayStats {
            usage: Usage::Normal,
            ..DelayStats::default()
        });
        assert!(!c.last_floor_raise().is_zero());
        c.set_paced_bitrate(c.target());
        advance_time(&now, 300 * MILLISECOND);
        c.on_delay_stats(DelayStats {
            usage: Usage::Over,
            ..DelayStats::default()
        });
        holdoffs.push(c.usage_floor_holdoff());
        advance_time(&now, 100 * MILLISECOND);
        c.on_delay_stats(DelayStats {
            usage: Usage::Normal,
            ..DelayStats::default()
        });
    }
    for i in 1..holdoffs.len() {
        assert!(holdoffs[i] >= holdoffs[i - 1]);
    }
    assert_eq!(*holdoffs.last().unwrap(), USAGE_FLOOR_MAX_HOLDOFF);

    advance_time(&now, USAGE_FLOOR_BACKOFF_RESET + SECOND);
    c.on_delay_stats(DelayStats {
        usage: Usage::Normal,
        ..DelayStats::default()
    });
    assert_eq!(c.usage_floor_holdoff(), SECOND);
}

#[test]
fn test_loss_estimate_adopts_delivered_rate_only_without_loss() {
    let now = Arc::new(Mutex::new(Time::from_unix(100, 0)));
    let e = LossBasedBwe::new(1_000_000, Some(mock_clock(&now)));
    e.raise_to_delivered_rate(3_000_000);
    assert_eq!(e.get_estimate(10_000_000).target_bitrate, 3_000_000);

    e.set_average_loss(0.05);
    e.raise_to_delivered_rate(6_000_000);
    assert_eq!(e.get_estimate(10_000_000).target_bitrate, 3_000_000);
}

#[test]
fn test_delivery_ratio_compares_send_and_receive_spans() {
    let base = Time::from_unix(100, 0);
    let mut rc = RateCalculator::new(500 * MILLISECOND);
    let acks: Vec<Acknowledgment> = (0..50)
        .map(|i| {
            let sent = base.add(i * 10 * MILLISECOND);
            Acknowledgment {
                size: 1200,
                departure: sent,
                arrival: sent.add(20 * MILLISECOND + i * 2 * MILLISECOND),
                ..Acknowledgment::default()
            }
        })
        .collect();
    rc.add(&acks, |_| {});
    let ratio = rc.delivery_ratio();
    assert!((0.82..=0.85).contains(&ratio), "ratio={ratio}");

    let mut short = RateCalculator::new(500 * MILLISECOND);
    short.add(&acks[..3], |_| {});
    assert_eq!(short.delivery_ratio(), 0.0);
}
