// SPDX-FileCopyrightText: 2026 The Pion community <https://pion.ly>
// SPDX-License-Identifier: MIT

use noxa_mediacc_gcc::{
    Acknowledgment, AdaptiveThreshold, ArrivalGroup, ArrivalGroupAccumulator, DelayStats,
    EstimatorFn, MAX_ARRIVAL_GROUP_PACKETS, MILLISECOND, OveruseDetector, SECOND, SlopeEstimator,
    State, Threshold, Time, Trendline, Usage, clamp_duration, clamp_int, inter_departure_time_pkt,
    inter_group_delay_variation,
};

// --- gcc_test.go ---

#[test]
fn test_clamp() {
    let cases = [
        (50, 50, 0, 100),
        (50, 50, 50, 100),
        (100, 100, 0, 100),
        (50, 3, 50, 100),
        (100, 150, 0, 100),
    ];
    for (expected, x, min_val, max_val) in cases {
        assert_eq!(clamp_int(x, min_val, max_val), expected);
        assert_eq!(clamp_duration(x, min_val, max_val), expected);
    }
}

// --- adaptive_threshold_test.go ---

#[test]
fn test_adaptive_threshold() {
    struct Case {
        name: &'static str,
        input: &'static [(i64, i64)],
        expected: &'static [Usage],
        initial_threshold: Option<i64>,
    }

    let cases = [
        Case {
            name: "empty",
            input: &[],
            expected: &[],
            initial_threshold: None,
        },
        Case {
            name: "firstInputIsAlwaysNormal",
            input: &[(SECOND, 0)],
            expected: &[Usage::Normal],
            initial_threshold: None,
        },
        Case {
            name: "singleOver",
            input: &[(0, 0), (20 * MILLISECOND, 0)],
            expected: &[Usage::Normal, Usage::Over],
            initial_threshold: Some(10 * MILLISECOND),
        },
        Case {
            name: "singleNormal",
            input: &[(0, 0), (5 * MILLISECOND, 0)],
            expected: &[Usage::Normal, Usage::Normal],
            initial_threshold: Some(10 * MILLISECOND),
        },
        Case {
            name: "singleUnder",
            input: &[(0, 0), (-20 * MILLISECOND, 0)],
            expected: &[Usage::Normal, Usage::Under],
            initial_threshold: Some(10 * MILLISECOND),
        },
        Case {
            name: "increaseThresholdOnOveruse",
            input: &[
                (0, 0),
                (25 * MILLISECOND, 30 * MILLISECOND),
                (13 * MILLISECOND, 30 * MILLISECOND),
            ],
            expected: &[Usage::Normal, Usage::Over, Usage::Normal],
            initial_threshold: Some(40 * MILLISECOND),
        },
        Case {
            name: "overuseAfterOveruse",
            input: &[
                (0, 0),
                (20 * MILLISECOND, 30 * MILLISECOND),
                (30 * MILLISECOND, 30 * MILLISECOND),
            ],
            expected: &[Usage::Normal, Usage::Over, Usage::Over],
            initial_threshold: Some(10 * MILLISECOND),
        },
    ];

    for tc in cases {
        let mut threshold = match tc.initial_threshold {
            Some(t) => AdaptiveThreshold::with_initial_threshold(t),
            None => AdaptiveThreshold::default(),
        };
        let mut usages = Vec::new();
        for &(estimate, delta) in tc.input {
            let (usage, _, _) = threshold.compare(estimate, delta);
            usages.push(usage);
        }
        assert_eq!(usages, tc.expected, "case {}", tc.name);
    }
}

// --- arrival_group_test.go ---

#[test]
fn test_arrival_group() {
    let zero = Time::default();

    let empty = ArrivalGroup::default();
    assert_eq!(empty.packets, Vec::new());
    assert_eq!(empty.arrival, zero);
    assert_eq!(empty.departure, zero);

    let single_ack = Acknowledgment::default();
    let single = ArrivalGroup::new(single_ack);
    assert_eq!(single.packets, vec![single_ack]);
    assert_eq!(single.arrival, zero);
    assert_eq!(single.departure, zero);

    let mut two = ArrivalGroup::new(Acknowledgment::default());
    let second_ack = Acknowledgment {
        departure: zero.add(SECOND),
        arrival: zero.add(SECOND),
        ..Acknowledgment::default()
    };
    two.add(second_ack);
    assert_eq!(two.packets, vec![Acknowledgment::default(), second_ack]);
    assert_eq!(two.arrival, zero.add(SECOND));
    assert_eq!(two.departure, zero.add(SECOND));

    let a0 = Acknowledgment {
        sequence_number: 0,
        size: 0,
        departure: zero.add(27 * MILLISECOND),
        arrival: zero,
        ..Acknowledgment::default()
    };
    let a1 = Acknowledgment {
        sequence_number: 1,
        size: 1,
        departure: zero.add(32 * MILLISECOND),
        arrival: zero.add(37 * MILLISECOND),
        ..Acknowledgment::default()
    };
    let a2 = Acknowledgment {
        sequence_number: 2,
        size: 2,
        departure: zero.add(50 * MILLISECOND),
        arrival: zero.add(56 * MILLISECOND),
        ..Acknowledgment::default()
    };
    let mut latest = ArrivalGroup::new(a0);
    latest.add(a1);
    latest.add(a2);
    assert_eq!(latest.packets, vec![a0, a1, a2]);
    assert_eq!(latest.arrival, zero.add(56 * MILLISECOND));
    assert_eq!(latest.departure, zero.add(50 * MILLISECOND));
}

#[test]
fn test_arrival_group_bounds_retained_packets() {
    let base = Time::from_unix(1000, 0);
    let ack = Acknowledgment {
        departure: base,
        arrival: base,
        size: 1200,
        ..Acknowledgment::default()
    };
    let mut g = ArrivalGroup::new(ack);
    for _ in 0..(4 * MAX_ARRIVAL_GROUP_PACKETS) {
        g.add(ack);
    }
    assert_eq!(g.packets.len(), MAX_ARRIVAL_GROUP_PACKETS);
}

// --- arrival_group_accumulator_test.go ---

#[test]
fn test_arrival_group_accumulator() {
    let zero = Time::default();
    let trigger = Acknowledgment {
        departure: zero.add(SECOND),
        arrival: zero.add(SECOND),
        ..Acknowledgment::default()
    };

    let cases: [(&str, Vec<Acknowledgment>, Vec<ArrivalGroup>); 6] = [
        ("emptyCreatesNoGroups", vec![], vec![]),
        (
            "createsSingleElementGroup",
            vec![
                Acknowledgment {
                    departure: zero,
                    arrival: zero.add(MILLISECOND),
                    ..Acknowledgment::default()
                },
                trigger,
            ],
            vec![ArrivalGroup {
                packets: vec![Acknowledgment {
                    departure: zero,
                    arrival: zero.add(MILLISECOND),
                    ..Acknowledgment::default()
                }],
                arrival: zero.add(MILLISECOND),
                departure: zero,
            }],
        ),
        (
            "createsTwoElementGroup",
            vec![
                Acknowledgment {
                    arrival: zero.add(15 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    departure: zero.add(3 * MILLISECOND),
                    arrival: zero.add(20 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                trigger,
            ],
            vec![ArrivalGroup {
                packets: vec![
                    Acknowledgment {
                        departure: zero,
                        arrival: zero.add(15 * MILLISECOND),
                        ..Acknowledgment::default()
                    },
                    Acknowledgment {
                        departure: zero.add(3 * MILLISECOND),
                        arrival: zero.add(20 * MILLISECOND),
                        ..Acknowledgment::default()
                    },
                ],
                arrival: zero.add(20 * MILLISECOND),
                departure: zero.add(3 * MILLISECOND),
            }],
        ),
        (
            "createsTwoArrivalGroups",
            vec![
                Acknowledgment {
                    departure: zero,
                    arrival: zero.add(15 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    departure: zero.add(3 * MILLISECOND),
                    arrival: zero.add(20 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    departure: zero.add(9 * MILLISECOND),
                    arrival: zero.add(30 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                trigger,
            ],
            vec![
                ArrivalGroup {
                    packets: vec![
                        Acknowledgment {
                            arrival: zero.add(15 * MILLISECOND),
                            ..Acknowledgment::default()
                        },
                        Acknowledgment {
                            departure: zero.add(3 * MILLISECOND),
                            arrival: zero.add(20 * MILLISECOND),
                            ..Acknowledgment::default()
                        },
                    ],
                    arrival: zero.add(20 * MILLISECOND),
                    departure: zero.add(3 * MILLISECOND),
                },
                ArrivalGroup {
                    packets: vec![Acknowledgment {
                        departure: zero.add(9 * MILLISECOND),
                        arrival: zero.add(30 * MILLISECOND),
                        ..Acknowledgment::default()
                    }],
                    arrival: zero.add(30 * MILLISECOND),
                    departure: zero.add(9 * MILLISECOND),
                },
            ],
        ),
        (
            "ignoresOutOfOrderPackets",
            vec![
                Acknowledgment {
                    departure: zero,
                    arrival: zero.add(15 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    departure: zero.add(6 * MILLISECOND),
                    arrival: zero.add(34 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    departure: zero.add(8 * MILLISECOND),
                    arrival: zero.add(30 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                trigger,
            ],
            vec![
                ArrivalGroup {
                    packets: vec![Acknowledgment {
                        departure: zero,
                        arrival: zero.add(15 * MILLISECOND),
                        ..Acknowledgment::default()
                    }],
                    arrival: zero.add(15 * MILLISECOND),
                    departure: zero,
                },
                ArrivalGroup {
                    packets: vec![Acknowledgment {
                        departure: zero.add(6 * MILLISECOND),
                        arrival: zero.add(34 * MILLISECOND),
                        ..Acknowledgment::default()
                    }],
                    arrival: zero.add(34 * MILLISECOND),
                    departure: zero.add(6 * MILLISECOND),
                },
            ],
        ),
        (
            "newGroupBecauseOfInterDepartureTime",
            vec![
                Acknowledgment {
                    sequence_number: 0,
                    departure: zero,
                    arrival: zero.add(4 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    sequence_number: 1,
                    departure: zero.add(3 * MILLISECOND),
                    arrival: zero.add(4 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    sequence_number: 2,
                    departure: zero.add(6 * MILLISECOND),
                    arrival: zero.add(10 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                Acknowledgment {
                    sequence_number: 3,
                    departure: zero.add(9 * MILLISECOND),
                    arrival: zero.add(10 * MILLISECOND),
                    ..Acknowledgment::default()
                },
                trigger,
            ],
            vec![
                ArrivalGroup {
                    packets: vec![
                        Acknowledgment {
                            sequence_number: 0,
                            departure: zero,
                            arrival: zero.add(4 * MILLISECOND),
                            ..Acknowledgment::default()
                        },
                        Acknowledgment {
                            sequence_number: 1,
                            departure: zero.add(3 * MILLISECOND),
                            arrival: zero.add(4 * MILLISECOND),
                            ..Acknowledgment::default()
                        },
                    ],
                    departure: zero.add(3 * MILLISECOND),
                    arrival: zero.add(4 * MILLISECOND),
                },
                ArrivalGroup {
                    packets: vec![
                        Acknowledgment {
                            sequence_number: 2,
                            departure: zero.add(6 * MILLISECOND),
                            arrival: zero.add(10 * MILLISECOND),
                            ..Acknowledgment::default()
                        },
                        Acknowledgment {
                            sequence_number: 3,
                            departure: zero.add(9 * MILLISECOND),
                            arrival: zero.add(10 * MILLISECOND),
                            ..Acknowledgment::default()
                        },
                    ],
                    departure: zero.add(9 * MILLISECOND),
                    arrival: zero.add(10 * MILLISECOND),
                },
            ],
        ),
    ];

    for (name, log, exp) in cases {
        let mut aga = ArrivalGroupAccumulator::new();
        let mut received = Vec::new();
        aga.add(&log, |ag| received.push(ag));
        assert_eq!(received, exp, "case {name}");
    }
}

// --- arrival_timing_test.go ---

#[test]
fn test_arrival_groups_ignore_initial_loss() {
    let base = Time::from_unix(100, 0);
    let acks = [
        Acknowledgment {
            departure: base,
            ..Acknowledgment::default()
        },
        Acknowledgment {
            departure: base.add(10 * MILLISECOND),
            arrival: base.add(60 * MILLISECOND),
            ..Acknowledgment::default()
        },
        Acknowledgment {
            departure: base.add(20 * MILLISECOND),
            arrival: base.add(70 * MILLISECOND),
            ..Acknowledgment::default()
        },
    ];
    let mut groups = Vec::new();
    ArrivalGroupAccumulator::new().add(&acks, |g| groups.push(g));
    assert_eq!(groups.len(), 1);
    assert!(!groups[0].arrival.is_zero());
}

#[test]
fn test_unequal_burst_widths_do_not_manufacture_queue_delay() {
    let base = Time::from_unix(100, 0);
    let ack = |ms: i64| {
        let sent = base.add(ms * MILLISECOND);
        Acknowledgment {
            departure: sent,
            arrival: sent.add(50 * MILLISECOND),
            ..Acknowledgment::default()
        }
    };
    let a = ArrivalGroup::new(ack(0));
    let mut b = ArrivalGroup::new(ack(10));
    b.add(ack(14));
    assert_eq!(inter_group_delay_variation(&a, &b), 0);
    assert_eq!(inter_departure_time_pkt(&b, ack(16)), 6 * MILLISECOND);
}

#[test]
fn test_arrival_burst_cannot_grow_beyond_one_hundred_milliseconds() {
    let base = Time::from_unix(100, 0);
    let acks: Vec<Acknowledgment> = (0..200)
        .map(|i| Acknowledgment {
            departure: base.add(i * 6 * MILLISECOND),
            arrival: base.add(SECOND + i * 4 * MILLISECOND),
            ..Acknowledgment::default()
        })
        .collect();
    let mut groups = 0;
    ArrivalGroupAccumulator::new().add(&acks, |group| {
        groups += 1;
        let duration = group.arrival.sub(group.packets[0].arrival);
        assert!(duration < 100 * MILLISECOND, "unbounded burst: {duration}");
    });
    assert!(groups >= 2);
}

#[test]
fn test_arrival_group_keeps_equal_and_reordered_departure_times() {
    let base = Time::from_unix(100, 0);
    let acks: Vec<Acknowledgment> = [0, 0, 4, 2, 20]
        .iter()
        .enumerate()
        .map(|(i, &ms)| Acknowledgment {
            departure: base.add(ms * MILLISECOND),
            arrival: base.add(SECOND + (i as i64) * 6 * MILLISECOND),
            ..Acknowledgment::default()
        })
        .collect();
    let mut groups = Vec::new();
    ArrivalGroupAccumulator::new().add(&acks, |g| groups.push(g));
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].packets.len(), 4);
    assert_eq!(groups[0].departure, base.add(4 * MILLISECOND));
}

#[test]
fn test_constant_four_millisecond_packet_train_closes_groups() {
    let base = Time::from_unix(100, 0);
    let acks: Vec<Acknowledgment> = (0..100)
        .map(|i| {
            let sent = base.add(i * 4 * MILLISECOND);
            Acknowledgment {
                departure: sent,
                arrival: sent.add(50 * MILLISECOND),
                ..Acknowledgment::default()
            }
        })
        .collect();
    let mut groups = 0;
    ArrivalGroupAccumulator::new().add(&acks, |group| {
        groups += 1;
        assert_eq!(group.packets.len(), 2);
    });
    assert_eq!(groups, 49);
}

// --- slope_estimator_test.go ---

#[test]
fn test_slope_estimator() {
    let zero = Time::default();
    let cases = [
        ("emptyReturnsEmpty", vec![], vec![]),
        (
            "simpleDeltaTest",
            vec![
                ArrivalGroup {
                    arrival: zero.add(5 * MILLISECOND),
                    departure: zero.add(15 * MILLISECOND),
                    packets: vec![],
                },
                ArrivalGroup {
                    arrival: zero.add(10 * MILLISECOND),
                    departure: zero.add(20 * MILLISECOND),
                    packets: vec![],
                },
            ],
            vec![DelayStats {
                measurement: 0,
                estimate: 0,
                threshold: 0,
                last_receive_delta: 5 * MILLISECOND,
                usage: Usage::Over,
                state: State::Increase,
                target_bitrate: 0,
                ..DelayStats::default()
            }],
        ),
        (
            "twoMeasurements",
            vec![
                ArrivalGroup {
                    arrival: zero.add(5 * MILLISECOND),
                    departure: zero.add(15 * MILLISECOND),
                    packets: vec![],
                },
                ArrivalGroup {
                    arrival: zero.add(10 * MILLISECOND),
                    departure: zero.add(20 * MILLISECOND),
                    packets: vec![],
                },
                ArrivalGroup {
                    arrival: zero.add(15 * MILLISECOND),
                    departure: zero.add(30 * MILLISECOND),
                    packets: vec![],
                },
            ],
            vec![
                DelayStats {
                    measurement: 0,
                    estimate: 0,
                    threshold: 0,
                    last_receive_delta: 5 * MILLISECOND,
                    usage: Usage::Over,
                    state: State::Increase,
                    target_bitrate: 0,
                    ..DelayStats::default()
                },
                DelayStats {
                    measurement: -5 * MILLISECOND,
                    estimate: -5 * MILLISECOND,
                    threshold: 0,
                    last_receive_delta: 5 * MILLISECOND,
                    usage: Usage::Over,
                    state: State::Increase,
                    target_bitrate: 0,
                    ..DelayStats::default()
                },
            ],
        ),
    ];

    for (name, ags, expected) in cases {
        let mut se = SlopeEstimator::new(EstimatorFn(|d| d));
        let received: Vec<DelayStats> = ags
            .into_iter()
            .filter_map(|ag| se.on_arrival_group(ag))
            .collect();
        assert_eq!(received, expected, "case {name}");
    }
}

// --- trendline_test.go ---

#[test]
fn test_trendline_separates_jitter_from_queue_growth() {
    for growth in [0, 5 * MILLISECOND, -5 * MILLISECOND] {
        let mut e = Trendline::new();
        let mut estimate = 0;
        for i in 0..200 {
            e.set_period(20 * MILLISECOND);
            let jitter = if i % 6 >= 3 {
                -8 * MILLISECOND
            } else {
                8 * MILLISECOND
            };
            estimate = e.update_estimate(growth + jitter);
        }
        let want = 4.0 * (growth as f64) / ((20 * MILLISECOND + growth) as f64);
        let got = (estimate as f64) / (MILLISECOND as f64);
        assert!(
            (got - want).abs() <= 0.1,
            "growth={growth} trend={got} want={want}"
        );
    }
}

#[test]
fn test_trendline_constant_queue_growth() {
    let mut e = Trendline::new();
    e.set_period(20 * MILLISECOND);
    let mut estimate = 0;
    for _ in 0..200 {
        estimate = e.update_estimate(5 * MILLISECOND);
    }
    let got = (estimate as f64) / (MILLISECOND as f64);
    assert!((got - 0.8).abs() <= 0.001, "got={got}");
}

#[test]
fn test_trendline_needs_window_and_handles_equal_arrival_times() {
    let mut e = Trendline::new();
    for _ in 0..19 {
        e.set_period(20 * MILLISECOND);
        assert_eq!(e.update_estimate(5 * MILLISECOND), 0);
    }
    let mut e = Trendline::new();
    for _ in 0..100 {
        e.set_period(MILLISECOND);
        assert_eq!(e.update_estimate(-MILLISECOND), 0);
    }
}

#[test]
fn test_trendline_does_not_keep_growing_after_delay_spike_drains() {
    let mut e = Trendline::new();
    e.set_period(20 * MILLISECOND);
    for _ in 0..30 {
        e.update_estimate(0);
    }
    e.update_estimate(100 * MILLISECOND);
    let mut estimate = 0;
    for _ in 0..5 {
        estimate = e.update_estimate(-20 * MILLISECOND);
    }
    assert!(estimate <= 0, "estimate={estimate}");
}

// --- overuse_detector_test.go ---

struct StaticThreshold(i64);

impl Threshold for StaticThreshold {
    fn compare(&mut self, estimate: i64, _delta: i64) -> (Usage, i64, i64) {
        if estimate > self.0 {
            (Usage::Over, estimate, self.0)
        } else if estimate < -self.0 {
            (Usage::Under, estimate, self.0)
        } else {
            (Usage::Normal, estimate, self.0)
        }
    }
}

#[test]
fn test_overuse_detector_uses_wire_time_for_batched_feedback() {
    for (name, measurement, want) in [
        ("constant delay", 0, Usage::Over),
        (
            "growing delay with short send interval",
            18 * MILLISECOND,
            Usage::Normal,
        ),
        (
            "shrinking delay with long send interval",
            -10 * MILLISECOND,
            Usage::Over,
        ),
    ] {
        let mut detector = OveruseDetector::new(StaticThreshold(MILLISECOND), 10 * MILLISECOND);
        let mut got = Vec::new();
        for estimate in [2 * MILLISECOND, 3 * MILLISECOND] {
            let ds = detector.on_delay_stats(DelayStats {
                estimate,
                last_receive_delta: 20 * MILLISECOND,
                measurement,
                ..DelayStats::default()
            });
            got.push(ds.usage);
        }
        assert_eq!(got, vec![Usage::Normal, want], "case {name}");
    }
}

#[test]
fn test_overuse_detector_compares_unscaled_delay_trend() {
    for (name, estimates, want) in [
        (
            "declining startup delay",
            [10 * MILLISECOND, 9 * MILLISECOND, 8 * MILLISECOND],
            Usage::Normal,
        ),
        (
            "persistent constant delay",
            [10 * MILLISECOND, 10 * MILLISECOND, 10 * MILLISECOND],
            Usage::Over,
        ),
    ] {
        let mut detector = OveruseDetector::new(AdaptiveThreshold::default(), 10 * MILLISECOND);
        let mut got = Usage::Normal;
        for estimate in estimates {
            got = detector
                .on_delay_stats(DelayStats {
                    estimate,
                    last_receive_delta: 20 * MILLISECOND,
                    ..DelayStats::default()
                })
                .usage;
        }
        assert_eq!(got, want, "case {name}");
    }
}

#[test]
fn test_overuse_persists_across_feedback_batch_phases() {
    for batch_size in [7_usize, 10, 13] {
        for phase in 0..batch_size {
            let mut filter = Trendline::new();
            let mut detector = OveruseDetector::new(AdaptiveThreshold::default(), 10 * MILLISECOND);
            for i in 0..200_usize {
                filter.set_period(10 * MILLISECOND);
                let delta = (4 + (i as i64) % 2) * MILLISECOND;
                let got = detector
                    .on_delay_stats(DelayStats {
                        measurement: delta,
                        estimate: filter.update_estimate(delta),
                        last_receive_delta: 10 * MILLISECOND + delta,
                        ..DelayStats::default()
                    })
                    .usage;
                if i > 100 && (i + phase).is_multiple_of(batch_size) {
                    assert_eq!(
                        got,
                        Usage::Over,
                        "batch {batch_size} phase {phase} sample {i}"
                    );
                }
            }
        }
    }
}

#[test]
fn test_overuse_detector_without_delay() {
    let cases: [(&str, Vec<i64>, Vec<Usage>, i64); 6] = [
        ("noEstimateNoUsage", vec![], vec![], 0),
        (
            "overuse",
            vec![0, 2 * MILLISECOND, 3 * MILLISECOND],
            vec![Usage::Normal, Usage::Normal, Usage::Over],
            13 * MILLISECOND,
        ),
        ("normaluse", vec![0], vec![Usage::Normal], 0),
        ("underuse", vec![-2 * MILLISECOND], vec![Usage::Under], 0),
        (
            "noOverUseBeforeDelay",
            vec![0, 3 * MILLISECOND, 5 * MILLISECOND],
            vec![Usage::Normal, Usage::Normal, Usage::Over],
            10 * MILLISECOND,
        ),
        (
            "overusePersistsUntilEstimateReentersThreshold",
            vec![0, 4 * MILLISECOND, 5 * MILLISECOND, 3 * MILLISECOND, 0],
            vec![
                Usage::Normal,
                Usage::Normal,
                Usage::Over,
                Usage::Over,
                Usage::Normal,
            ],
            0,
        ),
    ];

    for (name, estimates, expected, delay) in cases {
        let mut od = OveruseDetector::new(StaticThreshold(MILLISECOND), delay);
        let received: Vec<Usage> = estimates
            .into_iter()
            .map(|estimate| {
                od.on_delay_stats(DelayStats {
                    estimate,
                    last_receive_delta: delay,
                    ..DelayStats::default()
                })
                .usage
            })
            .collect();
        assert_eq!(received, expected, "case {name}");
    }
}
