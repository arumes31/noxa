use std::fs;
use std::path::PathBuf;

use noxa_grpcserver::proto::*;
use noxa_grpcserver::{MAX_PROTECTED_GRPC_RESPONSE_BYTES, encode_grpc_frame, method_scope};
use prost::Message as _;
use serde::Serialize;

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[derive(Serialize)]
struct VerifyBundle {
    auth_resp_frame_hex: String,
    list_channels_frame_hex: String,
    change_roles_frame_hex: String,
    change_channel_frame_hex: String,
    set_voice_frame_hex: String,
    ban_resp_frame_hex: String,
    event_frame_hex: String,
}

#[test]
fn golden() {
    let text = include_str!("../../../golden/grpcserver/golden.txt");

    let mut count = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "method_scope" => {
                let full = fields[1];
                match method_scope(full) {
                    Some(sc) => format!("method_scope\t{full}\ttrue\t{sc}"),
                    None => format!("method_scope\t{full}\tfalse\t"),
                }
            }
            "proto" => {
                let name = fields[1];
                let wire = match name {
                    "auth_resp_uid" => AuthenticateResponse {
                        user_id: "uid".into(),
                        ..Default::default()
                    }
                    .encode_to_vec(),
                    "auth_resp_ok" => AuthenticateResponse {
                        success: true,
                        user_id: "admin-1".into(),
                        ..Default::default()
                    }
                    .encode_to_vec(),
                    "list_channels" => ListChannelsResponse {
                        channels: vec![Channel {
                            id: "2".into(),
                            name: "Lobby".into(),
                            parent_id: String::new(),
                            max_clients: 10,
                            permanent: true,
                            current_clients: 3,
                            metadata: Default::default(),
                        }],
                    }
                    .encode_to_vec(),
                    "change_roles_req" => ChangeRolesRequest {
                        kind: "role_create".into(),
                        expected_revision: 7,
                        role_id: 10,
                        role_ids: vec![10, 20],
                        user_id: 5,
                        role: Some(RoleDefinition {
                            id: 10,
                            name: "Mod".into(),
                            position: 2,
                            color: "#ff0000".into(),
                            icon: String::new(),
                            hoist: true,
                            permissions: vec!["speak".into(), "connect".into()],
                            mentionable: true,
                        }),
                        channel: None,
                    }
                    .encode_to_vec(),
                    "change_channel_move_zero" => ChangeChannelRequest {
                        kind: "channel_move".into(),
                        expected_revision: 7,
                        channel_id: 12,
                        parent_id: 3,
                        sync_to_parent: true,
                        order_index: Some(0),
                        ..Default::default()
                    }
                    .encode_to_vec(),
                    "set_voice_muted" => SetMemberVoiceRequest {
                        client_id: "c1".into(),
                        channel_id: 2,
                        muted: Some(true),
                        deafened: None,
                    }
                    .encode_to_vec(),
                    "ban_resp_saved" => BanMemberResponse {
                        unique_id: "u1".into(),
                        persistence: BanPersistenceProto::Saved as i32,
                        expires_at: 1_700_000_000_000,
                        cleanup_pending: true,
                    }
                    .encode_to_vec(),
                    "set_server_text_clear" => SetServerTextRequest {
                        key: "motd".into(),
                        value: Some(String::new()),
                    }
                    .encode_to_vec(),
                    "set_chat_filters_clear" => SetChatFiltersRequest {
                        word_filter: Some(String::new()),
                        link_blacklist: None,
                        link_whitelist: None,
                    }
                    .encode_to_vec(),
                    "subscribe_req" => SubscribeEventsRequest {
                        event_types: vec![
                            EventType::RoleSnapshot as i32,
                            EventType::UserSpeaking as i32,
                        ],
                    }
                    .encode_to_vec(),
                    other => panic!("unknown proto golden case {other}"),
                };
                format!("proto\t{name}\t{}", hex_encode(&wire))
            }
            other => panic!("unexpected golden line {}: {other}", idx + 1),
        };
        assert_eq!(got, line, "golden mismatch on line {}", idx + 1);
        count += 1;
    }

    if let Ok(out_dir) = std::env::var("NOXA_GOLDEN_OUT") {
        let auth_frame = encode_grpc_frame(
            &AuthenticateResponse {
                success: true,
                user_id: "uid-rust".into(),
                ..Default::default()
            },
            MAX_PROTECTED_GRPC_RESPONSE_BYTES,
        )
        .unwrap();
        let list_ch_frame = encode_grpc_frame(
            &ListChannelsResponse {
                channels: vec![Channel {
                    id: "2".into(),
                    name: "Lobby".into(),
                    parent_id: String::new(),
                    max_clients: 10,
                    permanent: true,
                    current_clients: 1,
                    metadata: Default::default(),
                }],
            },
            MAX_PROTECTED_GRPC_RESPONSE_BYTES,
        )
        .unwrap();
        let cr_frame = encode_grpc_frame(
            &ChangeRolesRequest {
                kind: "role_create".into(),
                expected_revision: 7,
                role: Some(RoleDefinition {
                    name: "Moderators".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            MAX_PROTECTED_GRPC_RESPONSE_BYTES,
        )
        .unwrap();
        let cc_frame = encode_grpc_frame(
            &ChangeChannelRequest {
                kind: "channel_move".into(),
                expected_revision: 7,
                channel_id: 12,
                order_index: Some(0),
                ..Default::default()
            },
            MAX_PROTECTED_GRPC_RESPONSE_BYTES,
        )
        .unwrap();
        let sv_frame = encode_grpc_frame(
            &SetMemberVoiceRequest {
                client_id: "c1".into(),
                channel_id: 2,
                muted: Some(true),
                deafened: None,
            },
            MAX_PROTECTED_GRPC_RESPONSE_BYTES,
        )
        .unwrap();
        let ban_frame = encode_grpc_frame(
            &BanMemberResponse {
                unique_id: "u-ban".into(),
                persistence: BanPersistenceProto::Saved as i32,
                expires_at: 9999,
                cleanup_pending: false,
            },
            MAX_PROTECTED_GRPC_RESPONSE_BYTES,
        )
        .unwrap();
        let ev = Event {
            id: "ev-1".into(),
            r#type: EventType::RoleSnapshot as i32,
            timestamp: 1_700_000_000_000,
            payload: Some(event::Payload::RoleSnapshot(RoleSnapshotEvent {
                channels: vec![GetChannelInfoResponse {
                    channel_id: 2,
                    name: "Lobby".into(),
                    ..Default::default()
                }],
                clients: Vec::new(),
                speaking_client_ids: Vec::new(),
            })),
        };
        let ev_frame = encode_grpc_frame(&ev, MAX_PROTECTED_GRPC_RESPONSE_BYTES).unwrap();
        let bundle = VerifyBundle {
            auth_resp_frame_hex: hex_encode(&auth_frame),
            list_channels_frame_hex: hex_encode(&list_ch_frame),
            change_roles_frame_hex: hex_encode(&cr_frame),
            change_channel_frame_hex: hex_encode(&cc_frame),
            set_voice_frame_hex: hex_encode(&sv_frame),
            ban_resp_frame_hex: hex_encode(&ban_frame),
            event_frame_hex: hex_encode(&ev_frame),
        };
        fs::write(
            PathBuf::from(out_dir).join("grpcserver_interop.json"),
            serde_json::to_vec(&bundle).unwrap(),
        )
        .unwrap();
    }

    println!("golden grpcserver: {count} lines");
}
