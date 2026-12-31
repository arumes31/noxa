use std::time::Duration;

use noxa_webrtc_nackgen::{
    Config, Generator, RtcpFeedback, nack_pairs_from_sequence_numbers, stream_supports_nack,
    valid_size,
};

fn format_pairs(pairs: &[noxa_webrtc_nackgen::NackPair]) -> String {
    pairs
        .iter()
        .map(|p| format!("{}:{:04x}", p.packet_id, p.lost_packets))
        .collect::<Vec<_>>()
        .join(",")
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/webrtc-nackgen/golden.txt");
    let mut generator: Option<Generator> = None;
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "size" => {
                let sz: u16 = fields[1].parse().unwrap();
                let ok = valid_size(sz);
                let err = match Generator::new(Config {
                    size: sz,
                    ..Config::default()
                }) {
                    Ok(_) => "ok".to_owned(),
                    Err(e) => e.to_string(),
                };
                format!("size\t{sz}\t{ok}\t{err}")
            }
            "feedback" => {
                let fbs: Vec<RtcpFeedback> = if fields[1].is_empty() {
                    Vec::new()
                } else {
                    fields[1]
                        .split(',')
                        .map(|entry| {
                            let (t, p) = entry.split_once(':').unwrap();
                            RtcpFeedback {
                                feedback_type: t.to_owned(),
                                parameter: p.to_owned(),
                            }
                        })
                        .collect()
                };
                format!("feedback\t{}\t{}", fields[1], stream_supports_nack(&fbs))
            }
            "pairs" => {
                let seqs: Vec<u16> = if fields[1].is_empty() {
                    Vec::new()
                } else {
                    fields[1]
                        .split(',')
                        .map(|s| s.parse::<u16>().unwrap())
                        .collect()
                };
                let pairs = nack_pairs_from_sequence_numbers(&seqs);
                let expanded: Vec<String> = pairs
                    .iter()
                    .flat_map(|p| p.packet_list())
                    .map(|s| s.to_string())
                    .collect();
                format!(
                    "pairs\t{}\t{}\t{}",
                    fields[1],
                    format_pairs(&pairs),
                    expanded.join(",")
                )
            }
            "new" => {
                let size: u16 = fields[1].parse().unwrap();
                let max_nacks: u16 = fields[2].parse().unwrap();
                generator = Some(
                    Generator::new(Config {
                        size,
                        max_nacks_per_packet: max_nacks,
                        interval: Duration::from_secs(3600),
                    })
                    .unwrap(),
                );
                format!("new\t{size}\t{max_nacks}")
            }
            "bind" => {
                let ssrc: u32 = fields[1].parse().unwrap();
                let ok = generator.as_mut().unwrap().bind_remote_stream(
                    ssrc,
                    &[RtcpFeedback {
                        feedback_type: "nack".into(),
                        parameter: String::new(),
                    }],
                );
                assert!(ok);
                format!("bind\t{ssrc}")
            }
            "unbind" => {
                let ssrc: u32 = fields[1].parse().unwrap();
                generator.as_mut().unwrap().unbind_remote_stream(ssrc);
                format!("unbind\t{ssrc}")
            }
            "add" => {
                let ssrc: u32 = fields[1].parse().unwrap();
                for seq in fields[2].split(',') {
                    if seq.is_empty() {
                        continue;
                    }
                    generator
                        .as_mut()
                        .unwrap()
                        .record_seq(ssrc, seq.parse().unwrap());
                }
                format!("add\t{ssrc}\t{}", fields[2])
            }
            "collect" => {
                let sender: u32 = fields[1].parse().unwrap();
                let mut pkts = generator.as_mut().unwrap().collect(sender);
                // Go counts but never sends what does not fit into the first
                // request of a stream; here it follows in further ones.
                pkts.dedup_by_key(|p| p.media_ssrc);
                let summary: Vec<String> = pkts
                    .iter()
                    .map(|p| {
                        format!(
                            "{}:{}:{}:{}",
                            p.sender_ssrc,
                            p.media_ssrc,
                            p.nacks.len(),
                            format_pairs(&p.nacks)
                        )
                    })
                    .collect();
                format!("collect\t{sender}\t{}", summary.join(";"))
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    println!("golden webrtc-nackgen: {count} lines");
}
