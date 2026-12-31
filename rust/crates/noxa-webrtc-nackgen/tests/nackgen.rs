use std::time::{Duration, Instant};

use noxa_webrtc_nackgen::{
    Config, Generator, MAX_NACK_PAIRS, ReceiveLog, RtcpFeedback, TransportLayerNack,
};

fn nack_fb() -> Vec<RtcpFeedback> {
    vec![RtcpFeedback {
        feedback_type: "nack".into(),
        parameter: String::new(),
    }]
}

fn requested(pkts: &[TransportLayerNack]) -> Vec<u16> {
    let mut out = Vec::new();
    for pkt in pkts {
        for pair in &pkt.nacks {
            out.extend(pair.packet_list());
        }
    }
    out
}

#[test]
fn factory_rejects_invalid_size() {
    for size in [0u16, 32, 100, 513] {
        let err = Generator::new(Config {
            size,
            ..Config::default()
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "nackgen: size must be a power of two between 64 and 32768"
        );
    }
}

#[test]
fn collect_requests_missing_and_honours_retry_limit() {
    let mut g = Generator::new(Config {
        size: 64,
        max_nacks_per_packet: 2,
        interval: Duration::from_secs(3600),
    })
    .unwrap();
    assert!(g.bind_remote_stream(1, &nack_fb()));
    for seq in [10u16, 11, 14, 16] {
        g.record_seq(1, seq);
    }
    for round in 0..2 {
        let got = requested(&g.collect(7));
        assert_eq!(got, vec![12, 13, 15], "round {round}");
    }
    assert!(g.collect(7).is_empty(), "retry limit exceeded");

    // A recovered packet leaves the retry counters; new loss starts fresh.
    for seq in [12u16, 13, 15, 18] {
        g.record_seq(1, seq);
    }
    assert_eq!(requested(&g.collect(7)), vec![17]);
    assert_eq!(g.retry_count(1, 17), Some(1));
    assert_eq!(g.retry_count(1, 0), None);
    g.unbind_remote_stream(1);
    assert!(g.collect(7).is_empty());
}

#[test]
fn receive_log_large_forward_jump_clears_ring() {
    let mut log = ReceiveLog::new(64).unwrap();
    for seq in 0u16..64 {
        log.add(seq);
    }
    log.add(30000);
    let mut got = Vec::new();
    log.missing_seq_numbers(&mut got);
    assert_eq!(got.len(), 63);
    assert_eq!(got[0], 30000 - 63);
    assert_eq!(got[62], 29999);
}

#[test]
fn collect_full_window_is_linear() {
    let mut g = Generator::new(Config {
        size: 16384,
        max_nacks_per_packet: 26,
        interval: Duration::from_secs(3600),
    })
    .unwrap();
    assert!(g.bind_remote_stream(1, &nack_fb()));
    g.record_seq(1, 0);
    g.record_seq(1, 16383);
    let start = Instant::now();
    let mut first = Vec::new();
    for i in 0..30 {
        let pkts = g.collect(7);
        if i == 0 {
            first = pkts;
        }
    }
    assert!(start.elapsed() < Duration::from_secs(5));
    assert!(first.iter().all(|nack| nack.nacks.len() <= MAX_NACK_PAIRS));
    // A request that is counted is also sent.
    assert_eq!(requested(&first), (1..16383).collect::<Vec<u16>>());
}
