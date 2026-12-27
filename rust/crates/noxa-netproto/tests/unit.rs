//! Ported Go unit tests from `internal/netproto/*_test.go`.

use std::collections::HashMap;
use std::io::{self, Cursor, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_netproto::*;

fn encoded_frame(typ: u16, payload: &[u8]) -> Vec<u8> {
    let mut buf = Vec::new();
    write_frame(&mut buf, &Frame::new(typ, payload.to_vec())).expect("write_frame");
    buf
}

// --- frame_test.go & frame_pool_test.go ---

#[test]
fn read_and_write_frame() {
    let f = read_frame(&mut Cursor::new(&[
        0, 0, 0, 5, 0x12, 0x34, b'a', b'b', b'c',
    ]))
    .unwrap();
    assert_eq!(f.msg_type, 0x1234);
    assert_eq!(f.payload, b"abc");

    let empty = read_frame(&mut Cursor::new(&[0, 0, 0, 2, 0xab, 0xcd])).unwrap();
    assert_eq!(empty.msg_type, 0xabcd);
    assert!(empty.payload.is_empty());

    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0])),
        Err(FrameError::UnexpectedEof { .. })
    ));
    let err = read_frame(&mut Cursor::new(&[0, 0, 0, 1])).unwrap_err();
    assert!(err.to_string().contains("invalid frame length 1"));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0x10, 0, 1])),
        Err(FrameError::TooLarge)
    ));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0, 0, 5, 0x12, 0x34, b'a'])),
        Err(FrameError::UnexpectedEof { .. })
    ));

    let mut dst = Vec::new();
    write_frame(&mut dst, &Frame::new(0x1234, b"abc".to_vec())).unwrap();
    assert_eq!(dst, [0, 0, 0, 5, 0x12, 0x34, b'a', b'b', b'c']);

    let mut dst_empty = Vec::new();
    write_frame(&mut dst_empty, &Frame::new(0xabcd, Vec::new())).unwrap();
    assert_eq!(dst_empty, [0, 0, 0, 2, 0xab, 0xcd]);

    let too_big = Frame::new(0, vec![0; MAX_PAYLOAD_SIZE + 1]);
    assert!(matches!(
        write_frame(&mut Vec::new(), &too_big),
        Err(FrameError::TooLarge)
    ));
}

struct FailOnWriteCall {
    writes: usize,
    fail_on: usize,
}

impl Write for FailOnWriteCall {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        if self.writes == self.fail_on {
            return Err(io::Error::other("write failed"));
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn write_frame_propagates_writer_errors() {
    let frame = Frame::new(1, b"payload".to_vec());
    let e1 = write_frame(
        &mut FailOnWriteCall {
            writes: 0,
            fail_on: 1,
        },
        &frame,
    )
    .unwrap_err();
    assert!(e1.to_string().contains("writing header"));
    let e2 = write_frame(
        &mut FailOnWriteCall {
            writes: 0,
            fail_on: 2,
        },
        &frame,
    )
    .unwrap_err();
    assert!(e2.to_string().contains("writing payload"));
}

#[test]
fn read_frame_limit_pooled_matches_read_frame() {
    for size in [
        0usize,
        1,
        (4 << 10) - 2,
        4 << 10,
        (64 << 10) - 2,
        (64 << 10) + 5,
        MAX_PAYLOAD_SIZE,
    ] {
        let payload = vec![size as u8; size];
        let wire = encoded_frame(7, &payload);
        let mut f = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
        assert_eq!(f.msg_type, 7);
        assert_eq!(f.payload, payload);
        f.release();
        f.release();
        assert!(f.payload.is_empty());
    }

    let big = encoded_frame(1, &[0; 100]);
    assert!(matches!(
        read_frame_limit_pooled(&mut Cursor::new(&big), 50),
        Err(FrameError::TooLarge)
    ));
    assert!(matches!(
        read_frame_limit_pooled(&mut Cursor::new(&[0, 0, 0, 1, 9]), MAX_FRAME_SIZE),
        Err(FrameError::InvalidLength(1))
    ));
    assert!(read_frame_limit_pooled(&mut Cursor::new(&big[..20]), MAX_FRAME_SIZE).is_err());

    set_frame_poisoning(true);
    let wire = encoded_frame(3, br#"{"a":1}"#);
    let mut f = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
    f.release();
    set_frame_poisoning(false);
    assert!(f.payload.is_empty());
}

// --- udp_test.go ---

#[test]
fn udp_header_and_names() {
    assert_eq!(udp_msg_name(UDP_MSG_PING), "ping");
    assert_eq!(udp_msg_name(UDP_MSG_PONG), "pong");
    assert_eq!(udp_msg_name(0), "unknown");
    assert_eq!(udp_msg_name(0xff), "unknown");

    let pkt = [UDP_MSG_PING, 1, 2, 3];
    let (mt, payload) = parse_udp_header(&pkt).unwrap();
    assert_eq!(mt, UDP_MSG_PING);
    assert_eq!(payload, &[1, 2, 3]);
    assert_eq!(parse_udp_header(&[]), Err(UdpTooShort));
}

// --- pow_test.go ---

#[test]
fn pow_vector_solver_and_cancellation() {
    let prefix = b"0123456789abcdef";
    let digest = pow_digest(prefix, 0x0000_0102_0304_0506);
    let hex_digest: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex_digest,
        "0d1e59398619364f0d52dc2ce392a963092bade50b9de2a5d5999ca27f5fcec4"
    );

    let ch = PowChallenge {
        algorithm: POW_ALGORITHM.into(),
        prefix: prefix.to_vec(),
        difficulty: 12,
        expires_in: 60,
    };
    let nonce = solve_pow(&ch, || false).expect("solved");
    assert!(pow_solution_valid(prefix, nonce, 12));
    assert!(!pow_solution_valid(b"short", nonce, 12));

    let checks = AtomicUsize::new(0);
    let hard = PowChallenge {
        algorithm: POW_ALGORITHM.into(),
        prefix: prefix.to_vec(),
        difficulty: MAX_POW_DIFFICULTY,
        expires_in: 60,
    };
    assert_eq!(
        solve_pow(&hard, || checks.fetch_add(1, Ordering::Relaxed) >= 2),
        None
    );

    for seconds in [1, 42, 600] {
        assert_eq!(
            parse_restarting_reason(&restarting_reason(seconds)),
            Some(seconds)
        );
    }
    assert_eq!(
        restarting_reason(0),
        "server is restarting; try again in 1 seconds"
    );
}

// --- device_link_binding_test.go & revocation_interop_test.go & history_envelope_test.go ---

#[test]
fn device_link_binding_and_signout() {
    let binding = format!("tls-sha256:{}", "ab".repeat(32));
    assert!(valid_server_binding(&binding));
    assert!(!valid_server_binding(&format!(
        "tls-sha256:{}",
        "AB".repeat(32)
    )));
    assert!(!valid_server_binding("tls-sha256:ab"));
    assert!(!valid_server_binding(&format!(
        "sha256:{}",
        "ab".repeat(32)
    )));

    assert!(
        DeviceRequest {
            action: DEVICE_ACTION_SIGN_OUT.into(),
            ..Default::default()
        }
        .valid()
    );
    assert!(
        !DeviceRequest {
            action: DEVICE_ACTION_SIGN_OUT.into(),
            device_id: "master".into(),
            ..Default::default()
        }
        .valid()
    );
}

#[test]
fn history_envelope_roundtrip_and_refusals() {
    let records = br#"[{"peer":"bob","from":"bob","body":"hi","sent_at":5,"client_msg_id":"R1","protocol":"noxa-olm-v1","provenance":"authenticated"}]"#;
    let fake_sig = vec![0x11u8; 64];
    let plain = encode_history_chunk(
        HistoryHeader {
            source: "desk".into(),
            target: "phone".into(),
            transfer: "t1".into(),
            seq: 0,
            total: 1,
            ..Default::default()
        },
        records,
        |_| Ok::<_, &str>(fake_sig.clone()),
    )
    .unwrap();
    let (h, got) = decode_history_chunk(&plain).unwrap();
    assert_eq!(got, records);
    assert_eq!(h.signature, fake_sig);
    assert!(history_chunk_transcript(&h).is_ok());
    assert!(is_history_envelope(std::str::from_utf8(&plain).unwrap()));
    assert!(!is_history_envelope(std::str::from_utf8(records).unwrap()));

    assert!(decode_history_chunk(records).is_err());
    assert!(decode_history_chunk(&plain[..plain.len() - 2]).is_err());
    let mutated = String::from_utf8(plain)
        .unwrap()
        .replacen(r#""seq":0"#, r#""seq":1"#, 1);
    assert!(decode_history_chunk(mutated.as_bytes()).is_err());

    // Also verify the committed Go->JS deterministic fixture decodes identically.
    let fixture = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../mobile/unit/fixtures/history-envelope.txt"
    ))
    .expect("mobile history-envelope fixture");
    let normalized: Vec<u8> = fixture.into_iter().filter(|&b| b != b'\r').collect();
    let (fh, frecs) = decode_history_chunk(&normalized).expect("decode Go fixture");
    assert_eq!(frecs, records);
    assert_eq!(fh.source, "desk");
    assert_eq!(fh.target, "phone");
    assert_eq!(fh.transfer, "t1");
    assert_eq!(fh.seq, 0);
    assert_eq!(fh.total, 1);
    assert_eq!(fh.signature.len(), 64);
    let tr = history_chunk_transcript(&fh).unwrap();
    // Ensure we can re-encode byte-for-byte identically to the committed Go fixture.
    let reencoded = encode_history_chunk(
        HistoryHeader {
            source: "desk".into(),
            target: "phone".into(),
            transfer: "t1".into(),
            seq: 0,
            total: 1,
            ..Default::default()
        },
        records,
        |got_tr| {
            assert_eq!(got_tr, tr.as_slice());
            Ok::<_, &str>(fh.signature.clone())
        },
    )
    .unwrap();
    assert_eq!(reencoded, normalized);
}

// --- call_test.go ---

#[test]
fn private_call_lifecycle() {
    let mut c = CallSession {
        id: "call".into(),
        caller: "alice".into(),
        created_at: 100,
        ring_until: 130,
        revision: 1,
        participants: vec![
            CallParticipant {
                unique_id: "alice".into(),
                client_id: "a".into(),
                state: "accepted".into(),
                ..Default::default()
            },
            CallParticipant {
                unique_id: "bob".into(),
                client_id: "b".into(),
                state: "ringing".into(),
                ..Default::default()
            },
            CallParticipant {
                unique_id: "carol".into(),
                client_id: "c".into(),
                state: "ringing".into(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let orig = c.clone();
    c = c.change("bob", "accept", 110).unwrap();
    c = c.change("carol", "accept", 110).unwrap();
    c = c.change("alice", "leave", 120).unwrap();
    assert_eq!(c.ended_at, 0);
    c = c.change("bob", "leave", 121).unwrap();
    assert_eq!(c.ended_at, 121);
    assert_eq!(c.change("alice", "accept", 122), Err(CallError::Invalid));

    let accepted = orig.change("bob", "accept", 110).unwrap();
    assert_eq!(
        accepted.change("alice", "cancel", 111),
        Err(CallError::Invalid)
    );
    let (active, changed) = accepted.expire(130);
    assert!(changed);
    assert_eq!(active.ended_at, 0);
    assert_eq!(active.participants[2].state, "missed");
}

// --- conversation_test.go ---

#[test]
fn conversation_membership_and_envelopes() {
    let mut c = Conversation {
        id: "g".into(),
        name: "Friends".into(),
        owner: "alice".into(),
        revision: 1,
        epoch: 1,
        members: vec![ConversationMember {
            unique_id: "alice".into(),
            joined_epoch: 1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let req = |c: &Conversation, action: &str, target: &str| ConversationRequest {
        id: c.id.clone(),
        revision: c.revision,
        action: action.into(),
        target: target.into(),
        ..Default::default()
    };
    c = change_conversation(&c, "alice", &req(&c, "invite", "bob")).unwrap();
    assert_eq!(c.epoch, 1);
    assert!(c.members[1].pending);
    c = change_conversation(&c, "bob", &req(&c, "accept", "")).unwrap();
    assert_eq!(c.epoch, 2);
    assert_eq!(c.members[1].joined_epoch, 2);
    c = change_conversation(&c, "alice", &req(&c, "remove", "bob")).unwrap();
    assert_eq!(c.epoch, 3);
    assert_eq!(c.members.len(), 1);

    let body = STANDARD.encode([0u8; 40]);
    let mut envelopes = HashMap::new();
    envelopes.insert("alice".into(), body.clone());
    let send = ConversationSend {
        epoch: 3,
        reference: "ref".into(),
        envelopes,
        device_envelopes: HashMap::new(),
    };
    assert!(send.validate(&c, "alice").is_ok());

    let mut bad = send.clone();
    bad.envelopes
        .insert("alice".into(), STANDARD.encode([0u8; 18_001]));
    assert_eq!(bad.validate(&c, "alice"), Err(ConversationError::Invalid));
}

// --- chat_send_test.go & member_ack_test.go ---

#[test]
fn chat_accepted_exhaustive_matrix() {
    for scope in ["global", "channel", "unique", "client"] {
        let mut msg = ChatSend {
            client_msg_id: "reference".into(),
            ..Default::default()
        };
        match scope {
            "channel" => msg.channel_id = "7".into(),
            "unique" => msg.to_unique_id = "peer".into(),
            "client" => msg.to_client_id = "connection".into(),
            _ => {}
        }
        for disp in [CHAT_STORED, CHAT_RELAYED, CHAT_QUEUED, "unknown"] {
            for id in [-1, 0, 42] {
                let a = ChatAccepted {
                    client_msg_id: msg.client_msg_id.clone(),
                    channel_id: msg.channel_id.clone(),
                    to_unique_id: msg.to_unique_id.clone(),
                    to_client_id: msg.to_client_id.clone(),
                    disposition: disp.into(),
                    message_id: id,
                };
                let want =
                    ((scope == "global" || scope == "channel") && disp == CHAT_STORED && id > 0)
                        || ((scope == "unique" || scope == "client")
                            && disp == CHAT_RELAYED
                            && id == 0)
                        || (scope == "unique" && disp == CHAT_QUEUED && id == 0);
                assert_eq!(a.matches(&msg), want, "{scope}/{disp}/{id}");
            }
        }
    }
}

#[test]
fn client_removed_exhaustive_matrix() {
    for action in ["disconnect", "kick", "ban", "server ban"] {
        let mut msg = KickClient {
            client_id: "target".into(),
            from_server: action == "kick" || action == "server ban",
            ban: action == "ban" || action == "server ban",
            ..Default::default()
        };
        if action == "disconnect" {
            msg.expected_channel_id = 4;
        }
        for persistence in ["", BAN_SAVED, BAN_UNCONFIRMED, "unknown"] {
            for pending in [false, true] {
                for channel in [-1, 0, 4] {
                    let result = ClientRemoved {
                        client_id: msg.client_id.clone(),
                        from_server: msg.from_server,
                        ban: msg.ban,
                        channel_id: channel,
                        persistence: persistence.into(),
                        cleanup_pending: pending,
                    };
                    let want = (msg.ban
                        && channel == 0
                        && (persistence == BAN_SAVED || persistence == BAN_UNCONFIRMED))
                        || (!msg.ban && msg.from_server && channel == 0 && persistence.is_empty())
                        || (!msg.ban
                            && !msg.from_server
                            && channel > 0
                            && persistence.is_empty()
                            && !pending);
                    assert_eq!(result.matches(&msg), want);
                }
            }
        }
    }
}

// --- integration_bots_test.go ---

#[test]
fn bulk_delete_limit_boundary() {
    let ids: Vec<i64> = (1..=(MAX_BULK_DELETE_MESSAGES as i64 + 1)).collect();
    assert!(
        MessageBulkDelete {
            channel_id: 3,
            message_ids: ids[..MAX_BULK_DELETE_MESSAGES].to_vec(),
        }
        .valid()
    );
    assert!(
        !MessageBulkDelete {
            channel_id: 3,
            message_ids: ids,
        }
        .valid()
    );
    assert!(
        IntegrationScopesQuery {
            unique_id: "u".into()
        }
        .valid()
    );
    assert!(
        !IntegrationScopesQuery {
            unique_id: String::new()
        }
        .valid()
    );
}

// --- olm_directory_test.go & olm_admission_test.go ---

#[test]
fn olm_directory_depth_and_nil_frame() {
    assert!(decode_olm_directory_request(None).is_err());
    assert!(decode_olm_admission_request(None).is_err());
    // 9 levels deep scalar -> rejected by depth > 8 check.
    let deep = Frame::new(
        MSG_OLM_DIRECTORY_REQUEST.raw(),
        b"[[[[[[[[[1]]]]]]]]]".to_vec(),
    );
    assert!(decode_olm_directory_request(Some(&deep)).is_err());
}

// --- close_reason_test.go ---

#[test]
fn close_reason_list_is_complete() {
    assert_eq!(CONTROL_CLOSE_REASONS.len(), 17);
    assert_eq!(CONTROL_CLOSE_EOF.as_str(), "eof");
    assert_eq!(CONTROL_CLOSE_KICKED.as_str(), "kicked");
}
