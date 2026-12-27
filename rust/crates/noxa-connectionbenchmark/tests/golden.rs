//! Repeats every line of `rust/golden/connectionbenchmark/golden.txt`.

use noxa_connectionbenchmark::{BenchmarkResult, Options, Progress, Timing, run};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/connectionbenchmark/golden.txt"
);

#[tokio::test]
async fn golden() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "pin_reject" => {
                let name = fields[1];
                let pin = match name {
                    "empty" => String::new(),
                    "short" => "deadbeef".into(),
                    "non_hex" => "zz".repeat(32),
                    "too_long" => "ab".repeat(33),
                    other => panic!("unknown pin_reject {other}"),
                };
                let err = run(
                    Options {
                        address: "127.0.0.1:1".into(),
                        fingerprint: pin,
                        server_password: String::new(),
                    },
                    None,
                )
                .await
                .unwrap_err();
                format!("pin_reject\t{name}\t{err}")
            }
            "progress_json" => {
                let phase = fields[1].to_owned();
                let elapsed: i64 = fields[2].parse().unwrap();
                let json = serde_json::to_string(&Progress {
                    phase: phase.clone(),
                    elapsed_seconds: elapsed,
                })
                .unwrap();
                format!("progress_json\t{phase}\t{elapsed}\t{json}")
            }
            "result_json" => {
                let name = fields[1];
                let res = match name {
                    "zero_unknown" => BenchmarkResult {
                        duration_seconds: 20,
                        interval_ms: 20,
                        drain_seconds: 2,
                        sent: 1,
                        returned: 0,
                        unreturned: 1,
                        send_lateness: Some(Timing {
                            p50: 0.0,
                            p95: 0.0,
                            max: 0.0,
                        }),
                        ..Default::default()
                    },
                    "full" => BenchmarkResult {
                        duration_seconds: 20,
                        interval_ms: 20,
                        drain_seconds: 2,
                        sent: 1000,
                        returned: 998,
                        unreturned: 2,
                        duplicates: 1,
                        reordered: 3,
                        round_trip: Some(Timing {
                            p50: 12.34,
                            p95: 25.5,
                            max: 80.0,
                        }),
                        arrival_gap: Some(Timing {
                            p50: 20.0,
                            p95: 22.15,
                            max: 45.75,
                        }),
                        send_lateness: Some(Timing {
                            p50: 0.12,
                            p95: 1.5,
                            max: 3.0,
                        }),
                        protocol: "udp".into(),
                        candidate_type: "host".into(),
                        server_version: "0.7.1".into(),
                    },
                    other => panic!("unknown result_json {other}"),
                };
                let json = serde_json::to_string(&res).unwrap();
                let roundtrip: BenchmarkResult = serde_json::from_str(&json).unwrap();
                assert_eq!(roundtrip, res);
                format!("result_json\t{name}\t{json}")
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    println!("golden connectionbenchmark: {count} lines");
}
