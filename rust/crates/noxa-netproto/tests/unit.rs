//! Ported Go unit tests from `internal/netproto/*_test.go`.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, Cursor, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_gocompat_json::{self as json, Decode as _, Shape};
use noxa_netproto::*;
use sha2::{Digest as _, Sha256};

static POOL_TEST_LOCK: Mutex<()> = Mutex::new(());

struct PoisonGuard;

impl PoisonGuard {
    fn enable() -> Self {
        set_frame_poisoning(true);
        Self
    }
}

impl Drop for PoisonGuard {
    fn drop(&mut self) {
        set_frame_poisoning(false);
    }
}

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
        read_frame(&mut Cursor::new(&[])),
        Err(FrameError::Eof {
            stage: "reading length prefix"
        })
    ));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0])),
        Err(FrameError::UnexpectedEof {
            stage: "reading length prefix"
        })
    ));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0, 0, 2])),
        Err(FrameError::Eof {
            stage: "reading frame body"
        })
    ));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0, 0, 2, 0xab])),
        Err(FrameError::UnexpectedEof {
            stage: "reading frame body"
        })
    ));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0, 0, 5])),
        Err(FrameError::Eof {
            stage: "reading frame body"
        })
    ));
    let err = read_frame(&mut Cursor::new(&[0, 0, 0, 1])).unwrap_err();
    assert!(err.to_string().contains("invalid frame length 1"));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0x10, 0, 1])),
        Err(FrameError::TooLarge)
    ));
    assert!(matches!(
        read_frame(&mut Cursor::new(&[0, 0, 0, 5, 0x12, 0x34, b'a'])),
        Err(FrameError::UnexpectedEof {
            stage: "reading frame body"
        })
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
    let _guard = POOL_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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
        // PartialEq ignores pooled_tier.
        assert_eq!(f, Frame::new(7, payload.clone()));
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

    // Clone clears pooled_tier, so releasing a clone is a no-op and keeps its payload.
    let wire = encoded_frame(9, b"hello");
    let mut pooled = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
    let mut cloned = pooled.clone();
    assert_eq!(pooled, cloned);
    cloned.release();
    assert_eq!(cloned.payload, b"hello");
    pooled.release();
    assert!(pooled.payload.is_empty());

    // Pool pollution guard: grown or shrunk buffers must not pollute the tier pool.
    let mut grown = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
    grown.payload.reserve(100_000);
    assert!(grown.payload.capacity() > (4 << 10));
    grown.release();
    let mut shrunk = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
    shrunk.payload.shrink_to_fit();
    assert!(shrunk.payload.capacity() < (4 << 10));
    shrunk.release();
    let mut fresh = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
    assert_eq!(fresh.payload.capacity(), 4 << 10);
    fresh.release();

    // Isolated poisoning test with Drop guard.
    {
        let _poison = PoisonGuard::enable();
        let wire = encoded_frame(3, br#"{"a":1}"#);
        let mut f = read_frame_limit_pooled(&mut Cursor::new(&wire), MAX_FRAME_SIZE).unwrap();
        f.release();
        assert!(f.payload.is_empty());
    }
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
    // Unicode EqualFold ("\u{017f}ource") matches Go's encoding/json.
    let folded_header =
        String::from_utf8(plain.clone())
            .unwrap()
            .replacen(r#""source":"#, "\"\u{017f}ource\":", 1);
    let (fh_fold, frecs_fold) =
        decode_history_chunk(folded_header.as_bytes()).expect("unicode fold source");
    assert_eq!(fh_fold.source, "desk");
    assert_eq!(frecs_fold, records);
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
    // Rejoining member gets new joined_epoch (no prior history entitlement).
    c = change_conversation(&c, "alice", &req(&c, "invite", "bob")).unwrap();
    c = change_conversation(&c, "bob", &req(&c, "accept", "")).unwrap();
    assert_eq!(c.epoch, 4);
    assert_eq!(c.members[1].joined_epoch, 4);

    // Transfer ownership to bob and confirm former owner alice is denied delete & delete_message.
    let transferred = change_conversation(&c, "alice", &req(&c, "transfer", "bob")).unwrap();
    assert_eq!(transferred.owner, "bob");
    assert_eq!(transferred.epoch, c.epoch);
    for action in ["delete", "delete_message"] {
        let r = ConversationRequest {
            id: transferred.id.clone(),
            revision: transferred.revision,
            action: action.into(),
            message_id: 7,
            ..Default::default()
        };
        assert_eq!(
            change_conversation(&transferred, "alice", &r),
            Err(ConversationError::Denied)
        );
    }

    let body = STANDARD.encode([0u8; 40]);
    let mut envelopes = HashMap::new();
    envelopes.insert("alice".into(), body.clone());
    envelopes.insert("bob".into(), body.clone());
    let send = ConversationSend {
        epoch: 4,
        reference: "ref".into(),
        envelopes,
        device_envelopes: HashMap::new(),
    };
    assert!(send.validate(&c, "alice").is_ok());

    for invalid in [
        format!("{body}\n"),
        format!("{body}\r\n"),
        format!("{body}{}", "\n".repeat(23_000)),
        "plaintext".into(),
        STANDARD.encode([0u8; 18_001]),
    ] {
        let mut bad = send.clone();
        bad.envelopes.insert("alice".into(), invalid);
        assert_eq!(bad.validate(&c, "alice"), Err(ConversationError::Invalid));
    }

    // device_envelopes limit: 48 accepted, 49 rejected.
    let mut dev_ok = send.clone();
    for i in 0..MAX_CONVERSATION_DEVICE_ENVELOPES {
        dev_ok
            .device_envelopes
            .insert(format!("bob/dev-{i}"), body.clone());
    }
    assert!(dev_ok.validate(&c, "alice").is_ok());
    dev_ok
        .device_envelopes
        .insert("bob/dev-overflow".into(), body);
    assert_eq!(
        dev_ok.validate(&c, "alice"),
        Err(ConversationError::Invalid)
    );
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
                if !want {
                    continue;
                }
                for field in [
                    "reference",
                    "channel",
                    "unique",
                    "client",
                    "empty reference",
                ] {
                    let mut wrong = a.clone();
                    match field {
                        "reference" => wrong.client_msg_id.push_str("other"),
                        "channel" => wrong.channel_id.push_str("other"),
                        "unique" => wrong.to_unique_id.push_str("other"),
                        "client" => wrong.to_client_id.push_str("other"),
                        "empty reference" => wrong.client_msg_id.clear(),
                        _ => unreachable!(),
                    }
                    assert!(!wrong.matches(&msg), "{scope} accepted wrong {field}");
                }
            }
        }
    }
    assert!(
        !ChatAccepted {
            disposition: CHAT_STORED.into(),
            message_id: 42,
            ..Default::default()
        }
        .matches(&ChatSend::default())
    );
    // ChatSend carries per-device DM copies (codec.go: ChatSend.Copies).
    let with_copies = ChatSend {
        client_msg_id: "r1".into(),
        to_unique_id: "peer".into(),
        copies: vec![DmCopy {
            device_id: "phone".into(),
            text: "sealed".into(),
        }],
        ..Default::default()
    };
    assert_eq!(with_copies.copies.len(), 1);
    assert!(
        ChatAccepted {
            client_msg_id: "r1".into(),
            to_unique_id: "peer".into(),
            disposition: CHAT_QUEUED.into(),
            ..Default::default()
        }
        .matches(&with_copies)
    );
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
                    if !want {
                        continue;
                    }
                    for field in ["target", "from server", "ban"] {
                        let mut wrong = result.clone();
                        match field {
                            "target" => wrong.client_id = "other".into(),
                            "from server" => wrong.from_server = !wrong.from_server,
                            "ban" => wrong.ban = !wrong.ban,
                            _ => unreachable!(),
                        }
                        assert!(!wrong.matches(&msg), "{action} accepted wrong {field}");
                    }
                }
            }
        }
    }
    assert!(
        !ClientRemoved {
            channel_id: 4,
            ..Default::default()
        }
        .matches(&KickClient::default())
    );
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
fn olm_directory_strict_errors_and_canonical_names() {
    assert_eq!(
        decode_olm_directory_request(None),
        Err(OlmDirectoryError::Invalid)
    );
    assert!(decode_olm_admission_request(None).is_err());

    let mk = |raw: &[u8]| Frame::new(MSG_OLM_DIRECTORY_REQUEST.raw(), raw.to_vec());

    // Valid requests.
    let good_claim = br#"{"request_id":"retry-1","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone"}"#;
    assert!(decode_olm_directory_request(Some(&mk(good_claim))).is_ok());
    let own_ok = br#"{"request_id":"own-1","action":"own_state"}"#;
    let own = decode_olm_directory_request(Some(&mk(own_ok))).unwrap();
    assert_eq!(own.action, "own_state");

    // Trailing tokens/garbage map to OlmDirectoryError::Invalid (matching Go's olmdir.ErrInvalid).
    let mut trailing_obj = good_claim.to_vec();
    trailing_obj.extend_from_slice(b" {}");
    assert_eq!(
        decode_olm_directory_request(Some(&mk(&trailing_obj))),
        Err(OlmDirectoryError::Invalid)
    );
    let mut trailing_garbage = own_ok.to_vec();
    trailing_garbage.extend_from_slice(b" garbage");
    assert_eq!(
        decode_olm_directory_request(Some(&mk(&trailing_garbage))),
        Err(OlmDirectoryError::Invalid)
    );

    // Empty, malformed, unknown field, and wrong top-level type map to OlmDirectoryError::Json.
    for raw in [
        &b""[..],
        b"   ",
        br#"{"request_id":"#,
        br#"{"request_id":"a","action":"own_state","unknown":true}"#,
        b"123",
    ] {
        assert_eq!(
            decode_olm_directory_request(Some(&mk(raw))),
            Err(OlmDirectoryError::Json),
            "expected Json error for {:?}",
            String::from_utf8_lossy(raw)
        );
    }

    // Depth > 8, claim with bundle:{}, nested duplicate/Unicode-folded keys, own_state with target fields -> Invalid.
    for raw in [
        &b"[[[[[[[[[1]]]]]]]]]"[..],
        br#"{"request_id":"a","claim_until":1900000000,"action":"claim","account_epoch":1,"principal":"bob","device_id":"phone","bundle":{}}"#,
        br#"{"request_id":"a","action":"publish","bundle":{"signature":"","Signature":""}}"#,
        "{\"request_id\":\"a\",\"action\":\"publish\",\"bundle\":{\"signature\":\"\",\"\u{017f}ignature\":\"\"}}".as_bytes(),
        br#"{"request_id":"a","action":"own_state","principal":"bob"}"#,
        br#"{"request_id":"a","action":"own_state","device_id":"d"}"#,
        br#"{"request_id":"a","action":"own_state","account_epoch":1}"#,
    ] {
        assert_eq!(
            decode_olm_directory_request(Some(&mk(raw))),
            Err(OlmDirectoryError::Invalid),
            "expected Invalid error for {:?}",
            String::from_utf8_lossy(raw)
        );
    }
}

// --- close_reason_test.go ---

#[derive(Debug)]
struct UnformattableCloseError;

impl fmt::Display for UnformattableCloseError {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        panic!("diagnostics formatted a private error");
    }
}

impl std::error::Error for UnformattableCloseError {}

#[test]
fn close_reason_list_is_complete_and_never_formats_errors() {
    assert_eq!(CONTROL_CLOSE_REASONS.len(), 17);
    assert_eq!(CONTROL_CLOSE_EOF.as_str(), "eof");
    assert_eq!(CONTROL_CLOSE_KICKED.as_str(), "kicked");

    let cases = [
        (
            FrameError::Eof { stage: "read" },
            CONTROL_CLOSE_EOF,
            CONTROL_CLOSE_WRITE_ERROR,
        ),
        (
            FrameError::UnexpectedEof { stage: "read" },
            CONTROL_CLOSE_UNEXPECTED_EOF,
            CONTROL_CLOSE_WRITE_ERROR,
        ),
        (
            FrameError::Closed { stage: "read" },
            CONTROL_CLOSE_LOCAL,
            CONTROL_CLOSE_LOCAL,
        ),
        (
            FrameError::Io {
                stage: "read",
                source: io::Error::new(io::ErrorKind::TimedOut, UnformattableCloseError),
            },
            CONTROL_CLOSE_READ_TIMEOUT,
            CONTROL_CLOSE_WRITE_TIMEOUT,
        ),
        (
            FrameError::Io {
                stage: "read",
                source: io::Error::other(UnformattableCloseError),
            },
            CONTROL_CLOSE_READ_ERROR,
            CONTROL_CLOSE_WRITE_ERROR,
        ),
        (
            FrameError::TooLarge,
            CONTROL_CLOSE_FRAME_TOO_LARGE,
            CONTROL_CLOSE_WRITE_ERROR,
        ),
        (
            FrameError::InvalidLength(1),
            CONTROL_CLOSE_PROTOCOL_ERROR,
            CONTROL_CLOSE_WRITE_ERROR,
        ),
    ];
    for (err, want_read, want_write) in cases {
        assert_eq!(control_read_close_reason(&err), want_read);
        assert_eq!(control_write_close_reason(&err), want_write);
    }
}

// --- codec.go (ServerConfig::valid_limits) ---

#[test]
fn server_config_valid_limits() {
    let valid = ServerConfig {
        max_clients: 0,
        client_timeout_seconds: 30,
        opus_bitrate: 6_000,
        ..Default::default()
    };
    assert!(valid.valid_limits());
    assert!(
        ServerConfig {
            max_clients: 100_000,
            client_timeout_seconds: 86_400,
            opus_bitrate: 510_000,
            opus_fec: true,
            opus_dtx: true,
            opus_stereo: true,
            media_limits_management: true,
        }
        .valid_limits()
    );
    for bad in [
        ServerConfig {
            max_clients: -1,
            ..valid
        },
        ServerConfig {
            max_clients: 100_001,
            ..valid
        },
        ServerConfig {
            client_timeout_seconds: 29,
            ..valid
        },
        ServerConfig {
            client_timeout_seconds: 86_401,
            ..valid
        },
        ServerConfig {
            opus_bitrate: 5_999,
            ..valid
        },
        ServerConfig {
            opus_bitrate: 510_001,
            ..valid
        },
    ] {
        assert!(!bad.valid_limits(), "accepted invalid {bad:?}");
    }
}

// --- poll_test.go (Unicode SpecialCasing, EqualFold, bounds) ---

#[test]
fn poll_validation_unicode_and_bounds() {
    let now = 1_800_000_000i64;
    let base = PollDefinition {
        question: "When?".into(),
        options: vec!["Today".into(), "Tomorrow".into()],
        multiple: false,
        closes_at: now + 3600,
    };
    assert!(base.validate(now).is_ok());

    // Question length: 300 chars OK, 301 rejected.
    let mut p = base.clone();
    p.question = "a".repeat(300);
    assert!(p.validate(now).is_ok());
    p.question = "a".repeat(301);
    assert_eq!(p.validate(now), Err(PollError::Invalid));

    // Option length: 80 chars OK, 81 rejected; blank option rejected.
    let mut p = base.clone();
    p.options = vec!["a".repeat(80), "b".into()];
    assert!(p.validate(now).is_ok());
    p.options = vec!["a".repeat(81), "b".into()];
    assert_eq!(p.validate(now), Err(PollError::Invalid));
    p.options = vec!["A".into(), " ".into()];
    assert_eq!(p.validate(now), Err(PollError::Invalid));

    // Option count: 10 OK, 11 rejected.
    let mut p = base.clone();
    p.options = (0..10).map(|i| format!("opt-{i}")).collect();
    assert!(p.validate(now).is_ok());
    p.options.push("opt-10".into());
    assert_eq!(p.validate(now), Err(PollError::Invalid));

    // Go 1-to-1 Unicode lowercasing (no SpecialCasing expansion, no final sigma):
    for (opts, should_accept) in [
        (vec!["\u{0130}", "i"], false),
        (vec!["\u{0130}", "i\u{0307}"], true),
        (vec!["A\u{03A3}", "a\u{03C3}"], false),
        (vec!["A\u{03A3}", "a\u{03C2}"], true),
    ] {
        let mut p = base.clone();
        p.options = opts.into_iter().map(String::from).collect();
        assert_eq!(p.validate(now).is_ok(), should_accept, "{:?}", p.options);
    }

    // Unicode EqualFold in decode_poll ("que\u{017f}tion", "option\u{017f}", "clo\u{017f}e\u{017f}_at").
    let folded = format!(
        "{POLL_PREFIX}{{\"que\u{017f}tion\":\"When?\",\"option\u{017f}\":[\"A\",\"B\"],\"multiple\":true,\"clo\u{017f}e\u{017f}_at\":42}}"
    );
    let got = decode_poll(&folded).unwrap().unwrap();
    assert_eq!(got.question, "When?");
    assert_eq!(got.options, vec!["A", "B"]);
    assert!(got.multiple);
    assert_eq!(got.closes_at, 42);
}

// --- voice_diagnostics_test.go & stream_diagnostics_test.go ---

#[test]
fn voice_and_stream_diagnostics_edge_cases() {
    let base_track = || VoiceReceiverDiagnostics {
        ssrc: Some(123),
        track_id: "audio".into(),
        ..Default::default()
    };
    let base_report = || VoiceTelemetry {
        channel_id: 7,
        connection_state: "connected".into(),
        output_state: "running".into(),
        volume: 100,
        tracks: vec![base_track()],
        ..Default::default()
    };

    // Transport & audio senders allowlist, duplicate SSRC, ssrc == 0, len > 8.
    let mut rep = base_report();
    rep.transport = Some(VoiceIceTransport {
        protocol: "udp".into(),
        local_candidate: "relay".into(),
        remote_candidate: "host".into(),
        relay_protocol: "tcp".into(),
    });
    rep.senders = vec![VoiceSenderDiagnostics {
        ssrc: 456,
        sample_ms: Some(5000.0),
        packets_sent: Some(250.0),
        packets_per_second: Some(50.0),
        bitrate_bps: Some(32000.0),
        ..Default::default()
    }];
    assert!(rep.valid());

    // Invalid transport protocol/candidate.
    rep.transport.as_mut().unwrap().protocol = "192.0.2.9".into();
    assert!(!rep.valid());
    rep.transport.as_mut().unwrap().protocol = "tls".into();
    assert!(!rep.valid());
    rep.transport.as_mut().unwrap().protocol = "udp".into();
    rep.transport.as_mut().unwrap().relay_protocol = "tls".into();
    assert!(rep.valid());

    // Duplicate sender SSRC, ssrc == 0, len > 8.
    let dup_sender = rep.senders[0].clone();
    rep.senders.push(dup_sender);
    assert!(!rep.valid());
    rep.senders[1].ssrc = 0;
    assert!(!rep.valid());
    rep.senders = (1..=9u32)
        .map(|ssrc| VoiceSenderDiagnostics {
            ssrc,
            ..Default::default()
        })
        .collect();
    assert!(!rep.valid());
    rep.senders.pop();
    assert!(rep.valid());

    // Tracks: 64 accepted, 65 rejected, duplicate track_id rejected.
    let mut t_rep = base_report();
    t_rep.tracks = (0..MAX_VOICE_DIAGNOSTIC_TRACKS)
        .map(|i| VoiceReceiverDiagnostics {
            track_id: format!("t-{i}"),
            ..Default::default()
        })
        .collect();
    assert!(t_rep.valid());
    t_rep.tracks.push(VoiceReceiverDiagnostics {
        track_id: "t-overflow".into(),
        ..Default::default()
    });
    assert!(!t_rep.valid());
    t_rep.tracks.truncate(2);
    t_rep.tracks[1].track_id = t_rep.tracks[0].track_id.clone();
    assert!(!t_rep.valid());

    // Non-finite (NaN / +Inf / -Inf) on voice receiver measurements.
    for non_finite in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut r = base_report();
        r.tracks[0].packets_discarded = Some(non_finite);
        assert!(!r.valid());
        let mut r = base_report();
        r.tracks[0].discard_percent = Some(non_finite);
        assert!(!r.valid());
        let mut r = base_report();
        r.tracks[0].silent_concealed_samples = Some(non_finite);
        assert!(!r.valid());
        let mut r = base_report();
        r.tracks[0].buffer_minimum_ms = Some(non_finite);
        assert!(!r.valid());
    }

    // VideoSenderDiagnostics edge cases.
    let valid_video = VideoSenderDiagnostics {
        ssrc: 123,
        rid: "f".into(),
        slot: "screen".into(),
        generation: 9_007_199_254_740_993,
        codec: "video/vp8".into(),
        encoder_implementation: "libvpx".into(),
        quality_reason: "cpu".into(),
        encoder_vendor: "nvidia".into(),
        capture_backend: "native".into(),
        ..Default::default()
    };
    assert!(valid_video.valid());

    // Duplicate video_senders & len > 8.
    let mut v_rep = base_report();
    v_rep.video_senders = vec![valid_video.clone()];
    assert!(v_rep.valid());
    v_rep.video_senders.push(valid_video.clone());
    assert!(!v_rep.valid());
    v_rep.video_senders = (1..=9u32)
        .map(|ssrc| VideoSenderDiagnostics {
            ssrc,
            ..valid_video.clone()
        })
        .collect();
    assert!(!v_rep.valid());

    // Invalid vendor/backend/impl/codec/quality/rid/slot/ssrc/generation, NaN/±Inf,
    // retransmitted > sent, sample_ms: None with cpu_limited_ms, capture_width bounds,
    // remote_fraction_lost > 1.0, retransmit_percent > 100.0.
    let mut invalid_cases: Vec<VideoSenderDiagnostics> = Vec::new();
    let mut push_mut = |f: fn(&mut VideoSenderDiagnostics)| {
        let mut v = valid_video.clone();
        f(&mut v);
        invalid_cases.push(v);
    };
    push_mut(|v| v.ssrc = 0);
    push_mut(|v| v.generation = 0);
    push_mut(|v| v.rid = "unbounded".into());
    push_mut(|v| v.slot = "mic".into());
    push_mut(|v| v.codec = "192.0.2.1".into());
    push_mut(|v| v.encoder_implementation = "private device name".into());
    push_mut(|v| v.quality_reason = "arbitrary text".into());
    push_mut(|v| v.encoder_vendor = "NVIDIA".into());
    push_mut(|v| v.encoder_vendor = "qualcomm".into());
    push_mut(|v| v.capture_backend = "gpu".into());
    push_mut(|v| v.encoded_fps = Some(f64::NAN));
    push_mut(|v| v.encoded_fps = Some(f64::INFINITY));
    push_mut(|v| v.encoded_fps = Some(f64::NEG_INFINITY));
    push_mut(|v| {
        v.retransmitted_bytes = Some(11.0);
        v.bytes_sent = Some(10.0);
    });
    push_mut(|v| {
        v.retransmitted_packets = Some(11.0);
        v.packets_sent = Some(10.0);
    });
    push_mut(|v| {
        v.key_frames = Some(11.0);
        v.frames_encoded = Some(10.0);
    });
    push_mut(|v| {
        v.sample_ms = None;
        v.cpu_limited_ms = Some(1.0);
    });
    push_mut(|v| {
        v.sample_ms = Some(5000.0);
        v.bandwidth_limited_ms = Some(3000.0);
        v.cpu_limited_ms = Some(3000.0);
    });
    push_mut(|v| v.capture_width = Some(0.0));
    push_mut(|v| v.capture_width = Some(-1.0));
    push_mut(|v| v.capture_width = Some(1.5));
    push_mut(|v| v.capture_width = Some(16_385.0));
    push_mut(|v| v.capture_width = Some(f64::NAN));
    push_mut(|v| v.capture_height = Some(f64::INFINITY));
    push_mut(|v| v.remote_fraction_lost = Some(1.01));
    push_mut(|v| v.remote_fraction_lost = Some(-0.01));
    push_mut(|v| v.retransmit_percent = Some(100.1));
    push_mut(|v| v.retransmit_percent = Some(-0.1));

    for (i, case) in invalid_cases.iter().enumerate() {
        assert!(
            !case.valid(),
            "invalid VideoSenderDiagnostics[{i}] accepted"
        );
    }

    // Valid capture_width / capture_height / remote_fraction_lost / retransmit_percent boundaries.
    let mut ok_video = valid_video;
    ok_video.capture_width = Some(1.0);
    ok_video.capture_height = Some(16_384.0);
    ok_video.remote_fraction_lost = Some(1.0);
    ok_video.retransmit_percent = Some(100.0);
    ok_video.sample_ms = Some(5000.0);
    ok_video.bandwidth_limited_ms = Some(2000.0);
    ok_video.cpu_limited_ms = Some(3000.0);
    assert!(ok_video.valid());
}

// --- mobile_interop_test.go, revocation_interop_test.go & device_link_binding_test.go ---

fn json_string_fields(src: &[u8]) -> HashMap<String, String> {
    let Shape::Object(members) = json::shape(src).expect("json object") else {
        panic!("expected JSON object");
    };
    let mut map = HashMap::new();
    for (k, v) in members {
        if let Ok(Shape::String(s)) = json::shape(v) {
            map.insert(k, s);
        }
    }
    map
}

fn json_i64_field(src: &[u8], key: &str) -> i64 {
    let Shape::Object(members) = json::shape(src).expect("json object") else {
        panic!("expected JSON object");
    };
    for (k, v) in members {
        if k == key {
            let mut n = 0i64;
            n.decode(v).expect("i64");
            return n;
        }
    }
    panic!("missing {key}");
}

fn decode_pem_raw_key(pem: &str) -> Vec<u8> {
    let body: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
    STANDARD.decode(body).expect("pem base64")
}

#[test]
fn mobile_revocation_fixture_interop() {
    let raw = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../mobile/unit/fixtures/revocation.json"
    ))
    .expect("revocation.json");
    let fields = json_string_fields(&raw);
    let signed_at = json_i64_field(&raw, "signed_at");

    let transcript = device_revocation_transcript(
        &fields["principal"],
        &fields["signer_device_id"],
        &fields["device_id"],
        &fields["device_public_key_pem"],
        &fields["x25519_public_key"],
        signed_at,
        DEVICE_REVOCATION_REASON_USER,
    );
    assert_eq!(
        std::str::from_utf8(&transcript).unwrap(),
        fields["transcript"]
    );

    let signer_pub = decode_pem_raw_key(&fields["signer_public_key_pem"]);
    let sig = STANDARD.decode(&fields["signature"]).expect("sig b64");
    assert!(noxa_gocompat_ed25519::verify(
        &signer_pub,
        &transcript,
        &sig
    ));

    // Also verify deterministic signing from the Go fixture's seed matches byte-for-byte.
    let seed = Sha256::digest(b"noxa revocation signer");
    let mut priv_key = [0u8; 64];
    priv_key[..32].copy_from_slice(&seed);
    priv_key[32..].copy_from_slice(&signer_pub);
    let signed = noxa_gocompat_ed25519::sign(&priv_key, &transcript).expect("sign");
    assert_eq!(signed.as_slice(), sig.as_slice());
}

#[test]
fn mobile_interop_fixture_matches_rust() {
    let raw = std::fs::read(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../mobile/unit/fixtures/interop.json"
    ))
    .expect("interop.json");
    let f = json_string_fields(&raw);

    let seed = STANDARD.decode(&f["ed25519_seed"]).expect("seed");
    let pub_key = decode_pem_raw_key(&f["public_key_pem"]);
    let mut priv_key = [0u8; 64];
    priv_key[..32].copy_from_slice(&seed);
    priv_key[32..].copy_from_slice(&pub_key);

    assert_eq!(key_fingerprint(&f["public_key_pem"]), f["fingerprint"]);
    assert_eq!(
        login_binding_origin("https://chat.example"),
        f["login_binding"]
    );

    let challenge = STANDARD.decode(&f["challenge"]).expect("challenge");
    let mut login_msg =
        format!("{AUTH_CHALLENGE_SCHEME_V2}\n{}\n", f["login_binding"]).into_bytes();
    login_msg.extend_from_slice(&challenge);
    let login_sig = noxa_gocompat_ed25519::sign(&priv_key, &login_msg).expect("login sign");
    assert_eq!(STANDARD.encode(login_sig), f["login_signature"]);

    let secret = STANDARD.decode(&f["link_secret"]).expect("link_secret");
    let transcript =
        link_claim_transcript(&f["link_id"], &f["public_key_pem"], &f["x25519_public"]);
    assert_eq!(link_sas(&secret, &transcript), f["link_sas"]);
    assert_eq!(
        STANDARD.encode(link_proof(&secret, &transcript)),
        f["link_proof"]
    );
    assert_eq!(link_sas(f["code"].as_bytes(), &transcript), f["code_sas"]);

    let claim_tr = device_key_claim_transcript(
        &format!("link:{}", f["link_id"]),
        &f["public_key_pem"],
        &f["x25519_public"],
    );
    let claim_sig = noxa_gocompat_ed25519::sign(&priv_key, &claim_tr).expect("claim sign");
    assert_eq!(STANDARD.encode(claim_sig), f["claim_key_signature"]);

    let dev_claim_tr = device_key_claim_transcript(
        &device_key_claim_ref(&f["approval_principal"]),
        &f["public_key_pem"],
        &f["x25519_public"],
    );
    let dev_claim_sig =
        noxa_gocompat_ed25519::sign(&priv_key, &dev_claim_tr).expect("dev claim sign");
    assert_eq!(
        STANDARD.encode(dev_claim_sig),
        f["device_key_claim_signature"]
    );

    let approval_tr = device_approval_transcript(
        &f["approval_principal"],
        &f["approval_device"],
        &f["public_key_pem"],
        &f["x25519_public"],
    );
    assert_eq!(
        std::str::from_utf8(&approval_tr).unwrap(),
        f["approval_transcript"]
    );
    let approval_sig = noxa_gocompat_ed25519::sign(&priv_key, &approval_tr).expect("approval sign");
    assert_eq!(STANDARD.encode(approval_sig), f["approval_signature"]);
}

#[test]
fn device_link_binding_transcript_vector() {
    // Matches Go's internal/netproto/device_link_binding_test.go and mobile/unit/link-binding.test.mjs.
    let approver_pub = STANDARD
        .decode("ebVWLo/mVPlAeLES6KmLp5AfhTrmlb7X4OORC60ElmQ=")
        .expect("approver pub");
    let mut approver_priv = [0u8; 64];
    for (i, slot) in approver_priv[..32].iter_mut().enumerate() {
        *slot = 1 + (i as u8);
    }
    approver_priv[32..].copy_from_slice(&approver_pub);

    let device_pem = "-----BEGIN PUBLIC KEY-----\nC7w0aldmfDgBIL2cf9flHSxf3+o3zS9b9AWyxr9vLXg=\n-----END PUBLIC KEY-----\n";
    let x25519 = STANDARD.encode([0u8; 32]);
    let binding = format!("tls-sha256:{}", "ab".repeat(32));

    let transcript = device_link_binding_transcript("alice", "desk", device_pem, &x25519, &binding);
    let want_transcript =
        format!("noxa-device-link-binding-v1\nalice\ndesk\n{device_pem}\n{x25519}\n{binding}");
    assert_eq!(std::str::from_utf8(&transcript).unwrap(), want_transcript);

    let want_sig =
        "Kak/fnXht9tXtYMk67oi+hFrNyhG2QLcfsvCO26opePdVM1yBjor8LcXwXBXMDVp88OziP/ijwmCpi8dYzghAw==";
    let sig = noxa_gocompat_ed25519::sign(&approver_priv, &transcript).expect("sign");
    assert_eq!(STANDARD.encode(sig), want_sig);
    assert!(noxa_gocompat_ed25519::verify(
        &approver_pub,
        &transcript,
        &sig
    ));
}

#[test]
fn wire_json_codec_edge_cases() {
    // Embedded MediaLimitsChanged / MediaLimitsSaved flatten fields to the top level.
    let changed = MediaLimitsChanged {
        revision: 9,
        limits: MediaLimits {
            video_max_bitrate: 2_500_000,
            video_max_width: 1920,
            video_max_height: 1080,
        },
    };
    let f = encode(MSG_MEDIA_LIMITS_CHANGED, &changed).expect("encode");
    assert_eq!(
        std::str::from_utf8(&f.payload).unwrap(),
        r#"{"revision":"9","video_max_bitrate":2500000,"video_max_width":1920,"video_max_height":1080}"#
    );
    let back: MediaLimitsChanged = decode(Some(&f)).expect("decode");
    assert_eq!(back, changed);

    // IntegrationScopesSet preserves None (null) vs Some(vec![]) ([]).
    let f_nil = encode(
        MSG_EVENT,
        &IntegrationScopesSet {
            unique_id: "u".into(),
            full: true,
            scopes: None,
        },
    )
    .expect("encode nil scopes");
    assert_eq!(
        std::str::from_utf8(&f_nil.payload).unwrap(),
        r#"{"unique_id":"u","full":true,"scopes":null}"#
    );
    let f_empty = encode(
        MSG_EVENT,
        &IntegrationScopesSet {
            unique_id: "u".into(),
            full: false,
            scopes: Some(Vec::new()),
        },
    )
    .expect("encode empty scopes");
    assert_eq!(
        std::str::from_utf8(&f_empty.payload).unwrap(),
        r#"{"unique_id":"u","scopes":[]}"#
    );
    assert_eq!(
        decode::<IntegrationScopesSet>(Some(&f_empty))
            .unwrap()
            .scopes,
        Some(Vec::new())
    );
    assert_eq!(
        decode::<IntegrationScopesSet>(Some(&f_nil)).unwrap().scopes,
        None
    );

    // HistoryMessage uses JSON key "self" for is_self.
    let hm = HistoryMessage {
        peer: "bob".into(),
        from: "alice".into(),
        body: "hi".into(),
        sent_at: 5,
        is_self: true,
        ..Default::default()
    };
    let f_hm = encode(MSG_EVENT, &hm).expect("encode history msg");
    assert!(
        std::str::from_utf8(&f_hm.payload)
            .unwrap()
            .contains(r#""self":true"#)
    );
    assert_eq!(decode::<HistoryMessage>(Some(&f_hm)).unwrap(), hm);

    // FileEntry parses non-UTC RFC3339 offsets and normalizes to UTC on encode.
    let raw_fe =
        br#"{"name":"a.txt","size":1,"sha256":"00","uploaded_at":"2026-12-27T08:53:42.5+02:00"}"#;
    let fe: FileEntry = decode(Some(&Frame::new(
        MSG_FILE_LIST_RESPONSE.raw(),
        raw_fe.to_vec(),
    )))
    .expect("decode file entry with offset");
    let re = encode(MSG_FILE_LIST_RESPONSE, &fe).expect("re-encode file entry");
    assert!(
        std::str::from_utf8(&re.payload)
            .unwrap()
            .contains(r#""uploaded_at":"2026-12-27T06:53:42.5Z""#)
    );

    // decode_into preserves existing fields when payload is empty.
    let mut existing = Ping;
    decode_into(Some(&Frame::new(MSG_PING.raw(), Vec::new())), &mut existing).unwrap();
    let mut jc = JoinChannel {
        ack_requested: true,
        channel_id: 99,
        password: "pw".into(),
    };
    decode_into(
        Some(&Frame::new(MSG_JOIN_CHANNEL.raw(), Vec::new())),
        &mut jc,
    )
    .unwrap();
    assert_eq!(jc.channel_id, 99);

    // 1. Non-ASCII UTF-8 timestamps must return an error cleanly (no char-boundary panic).
    for bad_ts in [
        "{\"name\":\"a.txt\",\"size\":1,\"sha256\":\"00\",\"uploaded_at\":\"2026-01-01T00:00:\u{2028}Z\"}",
        "{\"name\":\"a.txt\",\"size\":1,\"sha256\":\"00\",\"uploaded_at\":\"2026-01-01T00:00:0\u{00e9}Z\"}",
    ] {
        let frame = Frame::new(MSG_FILE_LIST_RESPONSE.raw(), bad_ts.as_bytes().to_vec());
        assert!(
            decode::<FileEntry>(Some(&frame)).is_err(),
            "expected error for non-ASCII timestamp {bad_ts:?}"
        );
    }

    // 2. []byte JSON arrays reject -0, negatives, floats, and >255, while accepting null as 0.
    for bad_bytes in [
        &br#"{"challenge":[-0,1]}"#[..],
        br#"{"challenge":[-1]}"#,
        br#"{"challenge":[1.0]}"#,
        br#"{"challenge":[256]}"#,
    ] {
        let frame = Frame::new(MSG_AUTH_CHALLENGE.raw(), bad_bytes.to_vec());
        assert!(
            decode::<AuthChallenge>(Some(&frame)).is_err(),
            "expected error for {:?}",
            String::from_utf8_lossy(bad_bytes)
        );
    }
    let ok_bytes_frame = Frame::new(
        MSG_AUTH_CHALLENGE.raw(),
        br#"{"challenge":[null,1,255]}"#.to_vec(),
    );
    let ch: AuthChallenge = decode(Some(&ok_bytes_frame)).expect("decode byte array with null");
    assert_eq!(ch.challenge, vec![0, 1, 255]);

    // 3. ,string uint64 fields accept quoted "null" as a no-op (matching Go 1.27.5).
    let mut vsd = VideoSenderDiagnostics {
        generation: 42,
        ..Default::default()
    };
    decode_into(
        Some(&Frame::new(
            MSG_VOICE_TELEMETRY.raw(),
            br#"{"generation":"null"}"#.to_vec(),
        )),
        &mut vsd,
    )
    .expect("quoted null on ,string u64");
    assert_eq!(vsd.generation, 42);
    let vsd_fresh: VideoSenderDiagnostics = decode(Some(&Frame::new(
        MSG_VOICE_TELEMETRY.raw(),
        br#"{"generation":"null"}"#.to_vec(),
    )))
    .expect("fresh quoted null on ,string u64");
    assert_eq!(vsd_fresh.generation, 0);

    // 4. Option<T> merges into existing Some(...) on duplicate keys and decode_into,
    //    while explicit null still resets to None.
    let dup_opt_frame = Frame::new(
        MSG_VOICE_TELEMETRY.raw(),
        br#"{"transport":{"protocol":"udp"},"transport":{"local_candidate":"relay"}}"#.to_vec(),
    );
    let vt: VoiceTelemetry = decode(Some(&dup_opt_frame)).expect("decode duplicate Option<T>");
    assert_eq!(
        vt.transport,
        Some(VoiceIceTransport {
            protocol: "udp".into(),
            local_candidate: "relay".into(),
            ..Default::default()
        })
    );
    let mut vt_into = VoiceTelemetry {
        transport: Some(VoiceIceTransport {
            protocol: "tcp".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    decode_into(
        Some(&Frame::new(
            MSG_VOICE_TELEMETRY.raw(),
            br#"{"transport":{"remote_candidate":"host"}}"#.to_vec(),
        )),
        &mut vt_into,
    )
    .expect("decode_into merges Option<T>");
    assert_eq!(
        vt_into.transport,
        Some(VoiceIceTransport {
            protocol: "tcp".into(),
            remote_candidate: "host".into(),
            ..Default::default()
        })
    );
    decode_into(
        Some(&Frame::new(
            MSG_VOICE_TELEMETRY.raw(),
            br#"{"transport":null}"#.to_vec(),
        )),
        &mut vt_into,
    )
    .expect("decode_into null resets Option<T>");
    assert_eq!(vt_into.transport, None);

    // 5. parse_rfc3339_nano accepts >9 fractional second digits and truncates to nanoseconds.
    let long_frac = br#"{"name":"a.txt","size":1,"sha256":"00","uploaded_at":"2026-01-01T00:00:00.1234567899Z"}"#;
    let fe_frac: FileEntry = decode(Some(&Frame::new(
        MSG_FILE_LIST_RESPONSE.raw(),
        long_frac.to_vec(),
    )))
    .expect("decode >9 fractional digits");
    let re_frac = encode(MSG_FILE_LIST_RESPONSE, &fe_frac).expect("re-encode >9 fractional digits");
    assert!(
        std::str::from_utf8(&re_frac.payload)
            .unwrap()
            .contains(r#""uploaded_at":"2026-01-01T00:00:00.123456789Z""#)
    );

    // 6. OlmAdmissionResult.data maps JSON null to None and omits "data" on re-encode (Go `any`).
    let adm_null_frame = Frame::new(
        MSG_OLM_ADMISSION_RESULT.raw(),
        br#"{"request_id":"r","action":"begin","data":null}"#.to_vec(),
    );
    let mut adm: OlmAdmissionResult =
        decode(Some(&adm_null_frame)).expect("decode OlmAdmissionResult null data");
    assert_eq!(adm.data, None);
    let adm_re = encode(MSG_OLM_ADMISSION_RESULT, &adm).expect("encode OlmAdmissionResult");
    assert_eq!(
        std::str::from_utf8(&adm_re.payload).unwrap(),
        r#"{"request_id":"r","action":"begin"}"#
    );
    adm.data = Some(br#"{"ok":true}"#.to_vec());
    decode_into(Some(&adm_null_frame), &mut adm).expect("decode_into null clears any data");
    assert_eq!(adm.data, None);

    // 7. decode_opt_capability leaves existing capability intact on null, clears on "".
    let mut acr = AccessCheckResult::default();
    acr.decision.requirement = Some(noxa_authorization::Capability::from(
        "channel.speak".to_string(),
    ));
    decode_into(
        Some(&Frame::new(
            MSG_ACCESS_CHECK_RESULT.raw(),
            br#"{"decision":{"requirement":null}}"#.to_vec(),
        )),
        &mut acr,
    )
    .expect("null requirement is no-op");
    assert_eq!(
        acr.decision.requirement,
        Some(noxa_authorization::Capability::from(
            "channel.speak".to_string()
        ))
    );
    decode_into(
        Some(&Frame::new(
            MSG_ACCESS_CHECK_RESULT.raw(),
            br#"{"decision":{"requirement":""}}"#.to_vec(),
        )),
        &mut acr,
    )
    .expect("empty string requirement clears to None");
    assert_eq!(acr.decision.requirement, None);
}

#[test]
fn a_poll_without_a_vote_has_an_empty_list_of_choices() {
    let frame = noxa_netproto::encode(
        noxa_netproto::MSG_POLL_STATE,
        &noxa_netproto::PollState::default(),
    )
    .unwrap();
    let text = String::from_utf8(frame.payload).unwrap();
    assert!(text.contains(r#""choices":[]"#), "{text}");
}

/// The Go server sent [] here and never null; clients read these lists without
/// a check. Every other list may be null when it is empty.
#[test]
fn empty_lists_of_answers_are_lists() {
    use noxa_netproto::*;
    macro_rules! check {
        ($($ty:ident: $($field:literal)+;)+) => {$(
            let frame = encode(MSG_ERROR, &$ty::default()).unwrap();
            let json = String::from_utf8(frame.payload.clone()).unwrap();
            $(assert!(json.contains(concat!("\"", $field, "\":[]")), "{} {json}", stringify!($ty));)+
            decode::<$ty>(Some(&frame)).unwrap();
        )+};
    }
    check! {
        FileListResponse: "entries";
        FileVersionsResponse: "entries";
        EmojiListResponse: "emojis";
        ChatHistoryResponse: "messages";
        ChatPinsResponse: "pins";
        ChatKeyBundle: "keys";
        AuditLogResponse: "entries";
        BanListResponse: "bans";
        BanPage: "bans";
        Complaints: "entries";
        ComplaintPage: "entries";
        SubscriptionState: "channel_ids";
        IntegrationDeviceResult: "devices";
        VideoStreamDiagnostics: "layers";
        VideoStreamResult: "streams";
        VideoOperatorPublication: "layers" "viewers";
        VideoOperatorDiagnostics: "publications";
        VoiceTransportDiagnostics: "receiver_reports";
        Conversation: "members";
        ConversationResult: "conversations" "messages";
        DiscussionThread: "tags";
        DiscussionResult: "tags" "threads" "messages";
        MessageBulkDeleteResult: "deleted" "not_found";
        IntegrationScopes: "scopes";
        PollState: "counts";
        RoleChannelState: "roles" "grantable_capabilities" "destinations";
        RoleState: "manageable_role_ids";
        MediaControlSaved: "unique_ids" "channel_ids";
        WebhookResult: "hooks";
        CustomMetadataPage: "entries";
    }
    let frame = encode(MSG_ERROR, &RoleState::default()).unwrap();
    let json = String::from_utf8(frame.payload.clone()).unwrap();
    assert!(json.contains(r#""channels":[]"#), "{json}");
}
