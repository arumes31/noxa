//! Repeats every line of `rust/golden/integrationevents/golden.txt` and emits
//! protobuf wire bytes to `NOXA_GOLDEN_OUT` for Go `gen.go -verify`.

use std::path::PathBuf;

use noxa_broadcast::{
    ChannelNode, ClientInfo, IntegrationDevice, IntegrationEvent, IntegrationSpeaking, TreeSnapshot,
};
use noxa_integrationevents::{DeliveryState, Event, MAX_MESSAGE_BYTES};
use noxa_state::Channel;
use prost::Message as _;
use sha2::{Digest as _, Sha256};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/integrationevents/golden.txt"
);

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sample_snapshot(name: &str, c1_speak: bool, c2_speak: bool) -> TreeSnapshot {
    TreeSnapshot {
        unassigned_clients: vec![
            ClientInfo {
                client_id: "u-b".into(),
                unique_id: "uid-b".into(),
                nickname: "Bob".into(),
                channel_id: 0,
                is_speaking: false,
                ..Default::default()
            },
            ClientInfo {
                client_id: "u-a".into(),
                unique_id: "uid-a".into(),
                nickname: "Ann".into(),
                channel_id: 0,
                is_speaking: c2_speak,
                ..Default::default()
            },
        ],
        root_channels: vec![
            ChannelNode {
                channel: Channel {
                    channel_id: 20,
                    parent_id: 0,
                    name: "Music".into(),
                    topic: "Beats".into(),
                    channel_type: 2,
                    max_clients: 10,
                    client_count: 1,
                    opus_bitrate: 96_000,
                    opus_fec: true,
                    opus_dtx: false,
                    opus_stereo: true,
                    slow_mode_seconds: 5,
                    ..Default::default()
                },
                clients: vec![ClientInfo {
                    client_id: "c-2".into(),
                    unique_id: "uid-2".into(),
                    nickname: "Eve".into(),
                    channel_id: 20,
                    is_speaking: false,
                    ..Default::default()
                }],
                children: vec![],
                access: None,
            },
            ChannelNode {
                channel: Channel {
                    channel_id: 10,
                    parent_id: 0,
                    name: name.into(),
                    topic: "Welcome".into(),
                    channel_type: 2,
                    max_clients: 50,
                    client_count: 2,
                    opus_bitrate: 64_000,
                    opus_fec: true,
                    opus_dtx: true,
                    opus_stereo: false,
                    ..Default::default()
                },
                clients: vec![ClientInfo {
                    client_id: "c-1".into(),
                    unique_id: "uid-1".into(),
                    nickname: "Alice".into(),
                    channel_id: 10,
                    is_speaking: c1_speak,
                    ..Default::default()
                }],
                children: vec![ChannelNode {
                    channel: Channel {
                        channel_id: 15,
                        parent_id: 10,
                        name: "Sub".into(),
                        channel_type: 1,
                        max_clients: 5,
                        ..Default::default()
                    },
                    clients: vec![],
                    children: vec![],
                    access: None,
                }],
                access: None,
            },
        ],
        ..Default::default()
    }
}

#[test]
fn golden() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let out_dir = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    let mut ds = DeliveryState::new();
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let label = line.split('\t').next().unwrap();
        let (proj, want_speaking, cancelled, fail_deliver) = match label {
            "empty" => (IntegrationEvent::default(), true, false, false),
            "canceled" => (IntegrationEvent::default(), true, true, false),
            "speaking_unwanted" => (
                IntegrationEvent {
                    speaking: Some(IntegrationSpeaking {
                        client_id: "c-1".into(),
                        channel_id: 10,
                        speaking: true,
                    }),
                    ..Default::default()
                },
                false,
                false,
                false,
            ),
            "speaking_before_snap" => (
                IntegrationEvent {
                    speaking: Some(IntegrationSpeaking {
                        client_id: "c-1".into(),
                        channel_id: 10,
                        speaking: true,
                    }),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "snap_deliver_err" => (
                IntegrationEvent {
                    snapshot: Some(sample_snapshot("Lobby", false, false)),
                    ..Default::default()
                },
                true,
                false,
                true,
            ),
            "snap_initial" | "snap_dup" | "snap_after_speaking_stop" => (
                IntegrationEvent {
                    snapshot: Some(sample_snapshot("Lobby", false, false)),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "speaking_start" => (
                IntegrationEvent {
                    speaking: Some(IntegrationSpeaking {
                        client_id: "c-1".into(),
                        channel_id: 10,
                        speaking: true,
                    }),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "snap_after_speaking_start" => (
                IntegrationEvent {
                    snapshot: Some(sample_snapshot("Lobby", true, false)),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "speaking_stop" => (
                IntegrationEvent {
                    speaking: Some(IntegrationSpeaking {
                        client_id: "c-1".into(),
                        channel_id: 10,
                        speaking: false,
                    }),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "snap_activity_change" => (
                IntegrationEvent {
                    snapshot: Some(sample_snapshot("Lobby", false, true)),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "snap_topology_change" => (
                IntegrationEvent {
                    snapshot: Some(sample_snapshot("Main Hall", false, true)),
                    ..Default::default()
                },
                true,
                false,
                false,
            ),
            "device_changed" => (
                IntegrationEvent {
                    device: Some(IntegrationDevice {
                        action: "revoked".into(),
                        unique_id: "uid-1".into(),
                        reason: "user".into(),
                        device_id: "dev-42".into(),
                        kind: "desktop".into(),
                        name: "Workstation".into(),
                        fingerprint: "abcd 1234 5678 ef90".into(),
                        first_device: true,
                        approved_by: "dev-root".into(),
                        created_at: 1_700_000_000,
                        last_seen_at: 1_700_000_500,
                        revoked_at: 1_700_000_900,
                    }),
                    ..Default::default()
                },
                false,
                false,
                false,
            ),
            "too_many_items" => {
                let many = (0..10_001)
                    .map(|i| ClientInfo {
                        client_id: format!("m-{i:05}"),
                        ..Default::default()
                    })
                    .collect();
                (
                    IntegrationEvent {
                        snapshot: Some(TreeSnapshot {
                            unassigned_clients: many,
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    false,
                    false,
                    false,
                )
            }
            "too_large_device" => (
                IntegrationEvent {
                    device: Some(IntegrationDevice {
                        action: "linked".into(),
                        name: "a".repeat(MAX_MESSAGE_BYTES + 1),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                false,
                false,
                false,
            ),
            other => panic!("line {}: unknown label {other}", index + 1),
        };

        let mut delivered: Option<Event> = None;
        let res = ds.send(
            &proj,
            want_speaking,
            || cancelled,
            |ev| {
                if fail_deliver {
                    return Err("deliver failed");
                }
                delivered = Some(ev.clone());
                Ok(())
            },
        );
        let got = match res {
            Err(err) => format!("{label}\terr\t{err}"),
            Ok(()) => match delivered {
                None => format!("{label}\tnone"),
                Some(mut ev) => {
                    assert!(ev.timestamp > 0, "expected positive timestamp");
                    if let Some(dir) = &out_dir {
                        // Preserve non-zero timestamp for Go -verify so protobuf
                        // tag 3 (int64 timestamp) round-trips end-to-end.
                        let wire_with_ts = ev.encode_to_vec();
                        std::fs::write(dir.join(format!("{label}.pb")), &wire_with_ts)
                            .expect("write pb");
                    }
                    ev.timestamp = 0;
                    let wire = ev.encode_to_vec();
                    let sum = Sha256::digest(&wire);
                    format!(
                        "{label}\tok\t{}\t{}\t{}\t{}\t{}",
                        ev.id,
                        ev.r#type,
                        wire.len(),
                        hex(&sum),
                        hex(&wire)
                    )
                }
            },
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }

    println!("golden integrationevents: {count} lines");
}
