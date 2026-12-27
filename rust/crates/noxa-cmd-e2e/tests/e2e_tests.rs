use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_authorization::{
    Capability, ChannelChangeKind, MemberIdentity, MemberPage, Role, RoleChange, RoleChangeKind,
    RolePolicy,
};
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_cmd_e2e::nacl::{
    box_open, box_open_anonymous, box_precompute, box_seal, box_seal_anonymous, generate_keypair,
    random_bytes,
};
use noxa_cmd_e2e::{
    Client, ControlStream, ControlTlsMode, DeadlineTcpStream, FT_CHUNK, LineReader,
    MAX_DOWNLOAD_FILE_BYTES, Options, ParsedArgs, QueryEncode, QuerySession, READ_TIMEOUT,
    RoleScenario, TcpControlStream, TlsControlStream, chaos_join, check_chaos_outage_reply,
    check_denied_role_channel_delete, check_role_channel_lifecycle, check_role_lifecycle,
    check_role_profile_baseline, check_udp_addrs, complete_tls_handshake, control_tls_config,
    dial_auth, dial_file_transfer, dial_guest, dial_query, download_file, e2e_advertised_models,
    e2e_query_json, e2e_seal_dm, e2e_seal_scope, escape_e2e_query, expect_role_native_error,
    fetch_pub, fingerprint_verified_tls_config, http_get, parse_args, parse_http_target,
    parse_tls_fingerprint, prepare_role_scenario, query_response_timeout, read_event_raw,
    read_of_type_raw, read_role_chat, read_role_chat_rejection, read_role_file_denial,
    role_scenario_history, run_checks, server_name_for_address, server_name_for_host,
    split_host_port, verify_pinned_certs, verify_role_policy_restored, wait_for_role_membership,
};
use noxa_netproto::{
    AuthResponse, Authenticate, ChannelKey, ChatBroadcast, ChatHistoryResponse, ChatSend,
    Error as WireError, FileTransferInitResponse, Frame, KeyPublish, MSG_AUTH_RESPONSE,
    MSG_CHANNEL_KEY, MSG_CHAT_DELETE, MSG_CHAT_HISTORY_RESPONSE, MSG_CHAT_SEND, MSG_ERROR,
    MSG_EVENT, MSG_FILE_TRANSFER_INIT, MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_KEY_PUBLISH, MSG_PONG,
    MSG_ROLE_STATE, MSG_SNAPSHOT, MessageType, Pong, RoleChangeResult, RoleChannelChange,
    RoleChannelResult, RoleChannelSettings, RoleChannelState, RoleState, WireEncode, decode,
    encode, read_frame, write_frame,
};
use noxa_state::Channel;
use rustls::{ServerConfig, ServerConnection, StreamOwned};

/// In-memory `ControlStream` recording read deadlines and captured output,
/// mirroring Go's `deadlineRecordingConn`.
#[derive(Clone)]
struct SharedBuf {
    input: Arc<Mutex<Vec<u8>>>,
    input_pos: Arc<Mutex<usize>>,
    output: Arc<Mutex<Vec<u8>>>,
    read_deadline: Arc<Mutex<Option<Instant>>>,
    fail_write: bool,
}

impl SharedBuf {
    fn new() -> Self {
        Self {
            input: Arc::new(Mutex::new(Vec::new())),
            input_pos: Arc::new(Mutex::new(0)),
            output: Arc::new(Mutex::new(Vec::new())),
            read_deadline: Arc::new(Mutex::new(None)),
            fail_write: false,
        }
    }

    fn failing_writer() -> Self {
        let mut s = Self::new();
        s.fail_write = true;
        s
    }

    fn push_input(&self, bytes: &[u8]) {
        self.input.lock().unwrap().extend_from_slice(bytes);
    }

    fn queue_frame(&self, frame: &Frame) {
        let mut buf = Vec::new();
        write_frame(&mut buf, frame).expect("write_frame");
        self.push_input(&buf);
    }

    fn queue_msg<T: WireEncode>(&self, mt: MessageType, msg: &T) {
        let f = encode(mt, msg).expect("encode");
        self.queue_frame(&f);
    }

    fn queue_event_raw(&self, kind: &str, data_json: &str) {
        let payload = format!(
            "{{\"type\":{},\"data\":{data_json}}}",
            serde_json::to_string(kind).unwrap()
        );
        self.queue_frame(&Frame::new(MSG_EVENT.raw(), payload.into_bytes()));
    }

    fn queue_query_result<T: QueryEncode>(&self, result: &T) {
        let data = result.encode_query_json().expect("encode query json");
        let line = format!("data={}\nerror id=0 msg=ok\n", escape_e2e_query(&data));
        self.push_input(line.as_bytes());
    }

    fn remaining_input(&self) -> usize {
        let len = self.input.lock().unwrap().len();
        let pos = *self.input_pos.lock().unwrap();
        len.saturating_sub(pos)
    }

    fn output_string(&self) -> String {
        String::from_utf8_lossy(&self.output.lock().unwrap()).into_owned()
    }

    fn deadline_is_none(&self) -> bool {
        self.read_deadline.lock().unwrap().is_none()
    }
}

impl Read for SharedBuf {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let input = self.input.lock().unwrap();
        let mut pos = self.input_pos.lock().unwrap();
        if *pos >= input.len() {
            return Ok(0);
        }
        let n = (input.len() - *pos).min(buf.len());
        buf[..n].copy_from_slice(&input[*pos..*pos + n]);
        *pos += n;
        Ok(n)
    }
}

impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.fail_write {
            return Err(io::Error::other("uncertain write"));
        }
        self.output.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ControlStream for SharedBuf {
    fn set_read_deadline(&mut self, deadline: Option<Instant>) -> io::Result<()> {
        *self.read_deadline.lock().unwrap() = deadline;
        Ok(())
    }

    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn wire_json_str<T: WireEncode>(v: &T) -> String {
    let mut out = Vec::new();
    v.wire_encode(&mut out).expect("wire_encode");
    String::from_utf8(out).expect("utf8")
}

// --- chaos_gate_test.go ---

#[test]
fn test_chaos_outage_requires_backend_unavailable_error() {
    let cases = [
        (
            "backend_unavailable",
            encode(
                MSG_ERROR,
                &WireError {
                    code: 5,
                    message: "history query failed".to_owned(),
                    ..WireError::default()
                },
            )
            .unwrap(),
            false,
        ),
        (
            "successful_history",
            encode(MSG_CHAT_HISTORY_RESPONSE, &ChatHistoryResponse::default()).unwrap(),
            true,
        ),
        (
            "permission_denied",
            encode(
                MSG_ERROR,
                &WireError {
                    code: 4,
                    message: "permission denied".to_owned(),
                    ..WireError::default()
                },
            )
            .unwrap(),
            true,
        ),
        (
            "malformed_error",
            Frame::new(MSG_ERROR.raw(), br#""not an error object""#.to_vec()),
            true,
        ),
    ];
    for (name, frame, want_err) in cases {
        assert_eq!(
            check_chaos_outage_reply(&frame).is_err(),
            want_err,
            "case {name}"
        );
    }
}

// --- query_timeout_test.go ---

#[test]
fn test_query_response_timeout_covers_server_budgets() {
    for cmd in ["rolechange data={}", "channelchange data={}"] {
        let got = query_response_timeout(cmd);
        assert!(got > Duration::from_secs(40) && got <= Duration::from_secs(60));
    }
    for cmd in [
        "rolelist",
        "rolemembers data={}",
        "accesscheck data={}",
        "channelquery data={}",
    ] {
        let got = query_response_timeout(cmd);
        assert!(got > Duration::from_secs(10) && got <= Duration::from_secs(20));
    }
    assert_eq!(
        query_response_timeout("login client_login_name=rolechange"),
        READ_TIMEOUT
    );
}

// --- read_deadline_test.go ---

#[test]
fn test_read_event_releases_deadline_on_every_exit() {
    for outcome in ["event", "server_error", "invalid_event", "eof"] {
        let mut conn = SharedBuf::new();
        match outcome {
            "event" => conn.queue_event_raw("wanted", "null"),
            "server_error" => conn.queue_msg(
                MSG_ERROR,
                &WireError {
                    code: 5,
                    message: "unavailable".to_owned(),
                    ..WireError::default()
                },
            ),
            "invalid_event" => conn.queue_frame(&Frame::new(MSG_EVENT.raw(), b"{".to_vec())),
            _ => {}
        }
        let res = read_event_raw(&mut conn, "wanted", Duration::from_secs(1));
        assert_eq!(res.is_ok(), outcome == "event", "outcome={outcome}");
        assert!(conn.deadline_is_none(), "deadline retained on {outcome}");
    }
}

#[test]
fn test_chaos_join_with_early_scope_key_does_not_leave_read_deadline() {
    let conn = SharedBuf::new();
    let mut cl = Client::new(Box::new(conn.clone()), String::new()).expect("client");
    cl.client_id = "traffic".to_owned();
    let key = [7u8; 32];
    let sealed = box_seal_anonymous(&key, &cl.e2e_pub).expect("seal");
    conn.queue_msg(
        MSG_CHANNEL_KEY,
        &ChannelKey {
            channel_id: 42,
            key_id: 1,
            sealed_key: STANDARD.encode(sealed),
        },
    );
    conn.queue_event_raw("user_moved", r#"{"client_id":"traffic"}"#);
    chaos_join(&mut cl, 42).expect("chaos_join");
    assert_eq!(cl.scope_latest.get(&42), Some(&1));
    assert!(conn.deadline_is_none());
}

// --- tls_test.go ---

#[test]
fn test_control_tls_config_restricts_insecure_mode() {
    assert!(
        control_tls_config(
            "192.0.2.1:12333",
            &ControlTlsMode {
                insecure: true,
                ..ControlTlsMode::default()
            }
        )
        .is_err()
    );
    let cfg = control_tls_config(
        "127.0.0.1:12333",
        &ControlTlsMode {
            insecure: true,
            ..ControlTlsMode::default()
        },
    )
    .expect("loopback")
    .expect("enabled");
    assert!(cfg.insecure_loopback);
}

#[test]
fn test_pinned_tls_config_verifies_exact_certificate() {
    let dir = std::env::temp_dir().join(format!("noxa-e2e-pin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (cert, fingerprint) = noxa_tlscert::ensure(&dir, None, None, &["localhost"]).expect("cert");
    let leaf = cert.chain[0].as_ref();

    let expected = parse_tls_fingerprint(&fingerprint).expect("parse");
    verify_pinned_certs(&expected, &fingerprint, &[leaf]).expect("match");

    let wrong_str = format!("{}00", "00:".repeat(31));
    let wrong = parse_tls_fingerprint(&wrong_str).expect("parse wrong");
    assert!(verify_pinned_certs(&wrong, &wrong_str, &[leaf]).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_pinned_tls_handshake() {
    let dir = std::env::temp_dir().join(format!("noxa-e2e-hs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (cert, fingerprint) = noxa_tlscert::ensure(&dir, None, None, &["localhost"]).expect("cert");

    for (name, pin, want_err) in [
        ("matching pin", fingerprint.clone(), false),
        ("wrong pin", "00".repeat(32), true),
    ] {
        let client_cfg = fingerprint_verified_tls_config(&pin).expect(name);
        let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .expect("tls13")
            .with_no_client_auth()
            .with_single_cert(cert.chain.clone(), cert.key.clone_key())
            .expect("server cert");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let srv = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut conn = ServerConnection::new(Arc::new(server_cfg)).expect("server conn");
            conn.complete_io(&mut sock)
        });

        let mut sock = TcpStream::connect(addr).expect("connect");
        let mut conn = rustls::ClientConnection::new(
            Arc::new(client_cfg),
            noxa_cmd_e2e::server_name_for_address(&addr.to_string()).expect("server name"),
        )
        .expect("client conn");
        let res = conn.complete_io(&mut sock);
        if want_err {
            let err = res.expect_err(name);
            assert!(
                err.to_string().contains("TLS fingerprint ="),
                "{name}: got {err}"
            );
        } else {
            res.expect(name);
            let _ = StreamOwned::new(conn, sock);
            srv.join().expect("join").expect("server handshake");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_dial_file_transfer_requires_consistent_tls_metadata() {
    assert!(
        dial_file_transfer(
            "127.0.0.1:1",
            &FileTransferInitResponse {
                tls: true,
                ..FileTransferInitResponse::default()
            }
        )
        .is_err()
    );
    assert!(
        dial_file_transfer(
            "127.0.0.1:1",
            &FileTransferInitResponse {
                tls: false,
                tls_fingerprint: format!("{}00", "00:".repeat(31)),
                ..FileTransferInitResponse::default()
            }
        )
        .is_err()
    );
}

// --- main_test.go ---

#[test]
fn test_dial_guest_publishes_usable_encryption_key() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let scope_key = random_bytes::<32>().expect("random");
    let srv = thread::spawn(move || -> Result<(), String> {
        let (mut sock, _) = listener.accept().map_err(|e| e.to_string())?;
        let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
        let frame = read_frame(&mut sock).map_err(|e| e.to_string())?;
        let req: Authenticate = decode(Some(&frame)).map_err(|e| e.to_string())?;
        let pub_bytes = STANDARD
            .decode(&req.x25519_public_key)
            .map_err(|e| e.to_string())?;
        let public_key: [u8; 32] = pub_bytes
            .try_into()
            .map_err(|_| "bad public key length".to_owned())?;
        if public_key == [0u8; 32] {
            return Err("guest published all-zero public key".to_owned());
        }
        let sealed = box_seal_anonymous(&scope_key, &public_key)?;
        let resp = encode(
            MSG_AUTH_RESPONSE,
            &AuthResponse {
                ok: true,
                unique_id: "guest:test".to_owned(),
                client_id: "client-test".to_owned(),
                nickname: "guest".to_owned(),
                chat_keys: vec![ChannelKey {
                    channel_id: 0,
                    key_id: 7,
                    sealed_key: STANDARD.encode(sealed),
                }],
                ..AuthResponse::default()
            },
        )
        .map_err(|e| e.to_string())?;
        write_frame(&mut sock, &resp).map_err(|e| e.to_string())?;
        write_frame(&mut sock, &Frame::new(MSG_SNAPSHOT.raw(), b"{}".to_vec()))
            .map_err(|e| e.to_string())?;
        let published = read_frame(&mut sock).map_err(|e| e.to_string())?;
        let key: KeyPublish = decode(Some(&published)).map_err(|e| e.to_string())?;
        if published.msg_type != MSG_KEY_PUBLISH.raw() || key.public_key != req.x25519_public_key {
            return Err("guest did not publish authenticated encryption key".to_owned());
        }
        Ok(())
    });

    let guest = dial_guest(
        &addr.to_string(),
        &ControlTlsMode::default(),
        "guest",
        "",
        &[],
    )
    .expect("dial_guest");
    srv.join().expect("join").expect("server verification");
    assert_eq!(
        guest.scope_keys.get(&0).and_then(|m| m.get(&7)),
        Some(&scope_key)
    );
    assert_eq!(guest.scope_latest.get(&0), Some(&7));
}

// --- role_native_test.go ---

#[test]
fn test_role_chat_requires_correlated_encrypted_traffic() {
    let key = [8u8; 32];
    let body = "matching body is not sufficient";
    let blob = e2e_seal_scope(body, &key).expect("seal");
    for kind in [
        "valid",
        "other channel",
        "other account",
        "other client",
        "other reference",
        "direct",
        "plaintext",
        "missing stored id",
        "unknown key",
        "corrupt",
    ] {
        let conn = SharedBuf::new();
        let mut receiver = Client::from_stream(Box::new(conn.clone()));
        receiver.scope_keys.entry(7).or_default().insert(3, key);
        let mut chat = ChatBroadcast {
            id: 42,
            channel_id: "7".to_owned(),
            from_unique_id: "sender-uid".to_owned(),
            from_client_id: "sender-client".to_owned(),
            client_msg_id: "ref".to_owned(),
            enc: true,
            key_id: 3,
            text: blob.clone(),
            ..ChatBroadcast::default()
        };
        match kind {
            "other channel" => chat.channel_id = "8".to_owned(),
            "other account" => chat.from_unique_id = "other".to_owned(),
            "other client" => chat.from_client_id = "other".to_owned(),
            "other reference" => chat.client_msg_id = "other".to_owned(),
            "direct" => chat.direct = true,
            "plaintext" => {
                chat.text = body.to_owned();
                chat.enc = false;
            }
            "missing stored id" => chat.id = 0,
            "unknown key" => chat.key_id = 4,
            "corrupt" => chat.text = "broken".to_owned(),
            _ => {}
        }
        conn.queue_event_raw("chat", &wire_json_str(&chat));
        let res = read_role_chat(
            &mut receiver,
            "sender-uid",
            "sender-client",
            7,
            "ref",
            body,
            &[],
        );
        assert_eq!(res.is_ok(), kind == "valid", "kind={kind}: {res:?}");
    }
}

#[test]
fn test_role_denied_native_write_stops_owner_cleanup() {
    let query_conn = SharedBuf::new();
    let mut s = RoleScenario {
        query: QuerySession::from_stream(Box::new(query_conn.clone())),
        revision: 8,
        owner_id: 1,
        alice: MemberIdentity::default(),
        bob: MemberIdentity::default(),
        halted: false,
        role_ids: HashSet::new(),
        channel_ids: HashSet::new(),
    };
    let mut cl = Client::from_stream(Box::new(SharedBuf::failing_writer()));
    assert!(check_denied_role_channel_delete(&mut s, &mut cl, 7).is_err());
    assert!(s.halted);
    assert!(
        s.change_channel(RoleChannelChange {
            kind: ChannelChangeKind::DELETE,
            channel_id: 7,
            ..RoleChannelChange::default()
        })
        .is_err()
    );
    assert!(query_conn.output_string().is_empty());
}

#[test]
fn test_role_chat_rejection_does_not_accept_an_echo_before_the_error() {
    let conn = SharedBuf::new();
    let mut cl = Client::from_stream(Box::new(conn.clone()));
    cl.uid = "sender".to_owned();
    cl.client_id = "session".to_owned();
    let req = ChatSend {
        client_msg_id: "rejected-ref".to_owned(),
        ..ChatSend::default()
    };
    conn.queue_event_raw(
        "chat",
        &wire_json_str(&ChatBroadcast {
            client_msg_id: req.client_msg_id.clone(),
            from_unique_id: cl.uid.clone(),
            ..ChatBroadcast::default()
        }),
    );
    conn.queue_msg(
        MSG_ERROR,
        &WireError {
            code: 4,
            origin_type: MSG_CHAT_SEND.raw(),
            ..WireError::default()
        },
    );
    assert!(read_role_chat_rejection(&mut cl, &req, 4, "").is_err());
}

#[test]
fn test_role_chat_rejection_observer_does_not_skip_forbidden_reference() {
    let conn = SharedBuf::new();
    let mut cl = Client::from_stream(Box::new(conn.clone()));
    cl.uid = "observer".to_owned();
    cl.client_id = "observer-session".to_owned();
    conn.queue_event_raw(
        "chat",
        &wire_json_str(&ChatBroadcast {
            client_msg_id: "forbidden".to_owned(),
            from_unique_id: "other-sender".to_owned(),
            ..ChatBroadcast::default()
        }),
    );
    let err = read_role_chat(
        &mut cl,
        "observer",
        "observer-session",
        7,
        "marker",
        "body",
        &["forbidden"],
    )
    .expect_err("forbidden ref must fail");
    assert_eq!(err, "rejected native chat reached the observer");
}

#[test]
fn test_role_chat_history_fence_rejects_post_error_echo() {
    let conn = SharedBuf::new();
    let mut cl = Client::from_stream(Box::new(conn.clone()));
    conn.queue_event_raw(
        "chat",
        &wire_json_str(&ChatBroadcast {
            client_msg_id: "forbidden".to_owned(),
            ..ChatBroadcast::default()
        }),
    );
    conn.queue_msg(
        MSG_CHAT_HISTORY_RESPONSE,
        &ChatHistoryResponse {
            channel_id: 7,
            ..ChatHistoryResponse::default()
        },
    );
    assert!(role_scenario_history(&mut cl, 7, &["forbidden"]).is_err());
}

#[test]
fn test_role_native_error_requires_expected_operation() {
    for kind in ["valid", "wrong code", "wrong origin", "wrong detail"] {
        let mut conn = SharedBuf::new();
        let mut result = WireError {
            code: 2,
            origin_type: MSG_CHAT_SEND.raw(),
            message: "slow mode: wait".to_owned(),
            ..WireError::default()
        };
        match kind {
            "wrong code" => result.code = 5,
            "wrong origin" => result.origin_type = MSG_CHAT_DELETE.raw(),
            "wrong detail" => result.message = "invalid message".to_owned(),
            _ => {}
        }
        conn.queue_msg(MSG_ERROR, &result);
        let res = expect_role_native_error(&mut conn, MSG_CHAT_SEND, 2, "slow mode");
        assert_eq!(res.is_ok(), kind == "valid", "kind={kind}");
    }
}

// --- role_profile_test.go ---

#[test]
fn test_e2e_profile_rejects_invalid_options_before_network() {
    let cases = [
        Options {
            authorization_model: "typo".to_owned(),
            ..Options::default()
        },
        Options {
            authorization_model: "roles-v1".to_owned(),
            file_payload: 1,
            chaos: true,
            ..Options::default()
        },
        Options {
            authorization_model: "roles-v1".to_owned(),
            file_payload: 0,
            ..Options::default()
        },
        Options {
            authorization_model: "roles-v1".to_owned(),
            file_payload: (16 << 20) + 1,
            ..Options::default()
        },
    ];
    for o in cases {
        let mut out = Vec::new();
        assert_eq!(run_checks(o, &mut out), 2);
    }
}

#[test]
fn test_role_file_denial_rejects_token_after_error() {
    let conn = SharedBuf::new();
    conn.queue_msg(
        MSG_ERROR,
        &WireError {
            code: 4,
            origin_type: MSG_FILE_TRANSFER_INIT.raw(),
            ..WireError::default()
        },
    );
    conn.queue_msg(
        MSG_FILE_TRANSFER_INIT_RESPONSE,
        &FileTransferInitResponse {
            token: "must-not-be-issued".to_owned(),
            ..FileTransferInitResponse::default()
        },
    );
    conn.queue_msg(MSG_PONG, &Pong);
    let mut cl = Client::from_stream(Box::new(conn));
    assert!(read_role_file_denial(&mut cl).is_err());
}

fn role_profile_policy() -> RolePolicy {
    RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 10,
        roles: vec![Role {
            id: 10,
            name: "@everyone".to_owned(),
            permissions: vec![
                Capability::VIEW_CHANNEL,
                Capability::CONNECT,
                Capability::SEND_MESSAGES,
                Capability::READ_HISTORY,
            ],
            ..Role::default()
        }],
        ..RolePolicy::default()
    }
}

#[test]
fn test_role_profile_baseline_rejects_unsuitable_permissions() {
    check_role_profile_baseline(2, 3, &role_profile_policy()).expect("baseline valid");
    for cap in [
        Capability::ADMINISTRATOR,
        Capability::MANAGE_ROLES,
        Capability::MANAGE_CHANNELS,
        Capability::MANAGE_MESSAGES,
        Capability::BYPASS_SLOWMODE,
    ] {
        let mut p = role_profile_policy();
        p.roles[0].permissions.push(cap.clone());
        assert!(
            check_role_profile_baseline(2, 3, &p).is_err(),
            "accepted {cap}"
        );
    }
    let mut p = role_profile_policy();
    p.roles[0].permissions.clear();
    assert!(check_role_profile_baseline(2, 3, &p).is_err());
}

#[test]
fn test_role_policy_restoration_ignores_ordering_but_detects_changes() {
    let p = role_profile_policy();
    let mut q = role_profile_policy();
    q.revision += 1;
    q.roles[0].permissions.swap(0, 1);
    let before = role_profile_policy();
    verify_role_policy_restored(&p, &q).expect("reordered permissions equal");
    assert_eq!(p, before, "restoration check must not mutate input");
    q.roles[0].name = "changed".to_owned();
    assert!(verify_role_policy_restored(&p, &q).is_err());
}

#[test]
fn test_role_policy_restoration_uses_relative_rank() {
    let mut p = role_profile_policy();
    p.roles.push(Role {
        id: 20,
        name: "lower".to_owned(),
        position: 10,
        ..Role::default()
    });
    p.roles.push(Role {
        id: 30,
        name: "higher".to_owned(),
        position: 20,
        ..Role::default()
    });

    let mut q = role_profile_policy();
    q.roles.push(Role {
        id: 30,
        name: "higher".to_owned(),
        position: 2,
        ..Role::default()
    });
    q.roles.push(Role {
        id: 20,
        name: "lower".to_owned(),
        position: 1,
        ..Role::default()
    });
    verify_role_policy_restored(&p, &q).expect("unchanged relative rank");

    q.roles[1].position = 1;
    q.roles[2].position = 2;
    assert!(verify_role_policy_restored(&p, &q).is_err());
}

// --- role_protocol_test.go ---

#[test]
fn test_e2e_native_selected_model_before_keys_or_session() {
    for guest in [false, true] {
        for selected in ["", "roles-v1"] {
            for returned in ["", "roles-v1", "future"] {
                let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = ln.local_addr().expect("addr");
                let sel = selected.to_owned();
                let ret = returned.to_owned();
                let srv = thread::spawn(move || -> Result<(), String> {
                    let (mut sock, _) = ln.accept().map_err(|e| e.to_string())?;
                    let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
                    let frame = read_frame(&mut sock).map_err(|e| e.to_string())?;
                    let req: Authenticate = decode(Some(&frame)).map_err(|e| e.to_string())?;
                    if req.anonymous != guest
                        || req.authorization_models != e2e_advertised_models(&sel)
                    {
                        return Err("wrong authentication request".to_owned());
                    }
                    let resp = encode(
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            ok: true,
                            authorization_model: ret.clone(),
                            client_id: "self".to_owned(),
                            unique_id: "uid".to_owned(),
                            ..AuthResponse::default()
                        },
                    )
                    .map_err(|e| e.to_string())?;
                    write_frame(&mut sock, &resp).map_err(|e| e.to_string())?;
                    if sel != ret {
                        if read_frame(&mut sock).is_ok() {
                            return Err("published after mismatch".to_owned());
                        }
                        return Ok(());
                    }
                    let pub_bytes = STANDARD
                        .decode(&req.x25519_public_key)
                        .map_err(|e| e.to_string())?;
                    let public: [u8; 32] =
                        pub_bytes.try_into().map_err(|_| "missing key".to_owned())?;
                    let sealed = box_seal_anonymous(&[8u8; 32], &public)?;
                    let ck = encode(
                        MSG_CHANNEL_KEY,
                        &ChannelKey {
                            channel_id: 0,
                            key_id: 7,
                            sealed_key: STANDARD.encode(sealed),
                        },
                    )
                    .map_err(|e| e.to_string())?;
                    write_frame(&mut sock, &ck).map_err(|e| e.to_string())?;
                    let snap = serde_json::to_vec(&TreeSnapshot::default()).unwrap();
                    write_frame(&mut sock, &Frame::new(MSG_SNAPSHOT.raw(), snap))
                        .map_err(|e| e.to_string())?;
                    let pub_frame = read_frame(&mut sock).map_err(|e| e.to_string())?;
                    if pub_frame.msg_type != MSG_KEY_PUBLISH.raw() {
                        return Err("expected key publish".to_owned());
                    }
                    Ok(())
                });

                let tls = ControlTlsMode::default();
                let res = if guest {
                    dial_guest(&addr.to_string(), &tls, "test", "", &[selected])
                } else {
                    dial_auth(&addr.to_string(), &tls, "nickname", "pw", "", &[selected])
                };
                srv.join().expect("join").expect("server check");
                if selected == returned {
                    let c = res.expect("compatible session");
                    assert_eq!(c.scope_latest.get(&0), Some(&7));
                    assert_eq!(c.uid, "uid");
                } else {
                    let err = res.err().expect("mismatch must fail");
                    assert!(err.contains("profile"), "err={err}");
                }
            }
        }
    }
}

#[test]
fn test_e2e_query_model_and_escaped_credentials() {
    for confirmed in [true, false] {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = ln.local_addr().expect("addr");
        let srv = thread::spawn(move || -> Result<(), String> {
            let (mut sock, _) = ln.accept().map_err(|e| e.to_string())?;
            let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
            sock.write_all(b"banner\nhint\n")
                .map_err(|e| e.to_string())?;
            let mut reader = BufReader::new(sock.try_clone().map_err(|e| e.to_string())?);
            let mut line = String::new();
            reader.read_line(&mut line).map_err(|e| e.to_string())?;
            if line != "login uid= p\\sa\\\\ss\\nword authorization_model=roles-v1\n" {
                return Err(format!("login line mismatch: {line:?}"));
            }
            let reply = if confirmed {
                "authorization_model=roles-v1\nerror id=0 msg=ok\n"
            } else {
                "error id=0 msg=ok\n"
            };
            sock.write_all(reply.as_bytes())
                .map_err(|e| e.to_string())?;
            if !confirmed {
                let mut one = [0u8; 1];
                let n = sock.read(&mut one).unwrap_or(0);
                if n > 0 {
                    return Err("mismatch retained connection".to_owned());
                }
            }
            Ok(())
        });

        let res = dial_query(&addr.to_string(), "uid=", "p a\\ss\nword", &["roles-v1"]);
        srv.join().expect("join").expect("server");
        assert_eq!(res.is_ok(), confirmed);
    }
}

#[test]
fn test_e2e_role_membership_checks_exact_snapshot_and_captures_keys() {
    let conn = SharedBuf::new();
    let mut c = Client::new(Box::new(conn.clone()), String::new()).expect("client");
    c.client_id = "self".to_owned();
    let sealed = box_seal_anonymous(&[8u8; 32], &c.e2e_pub).expect("seal");
    conn.queue_msg(
        MSG_CHANNEL_KEY,
        &ChannelKey {
            channel_id: 42,
            key_id: 7,
            sealed_key: STANDARD.encode(sealed),
        },
    );
    for id in ["other", "self"] {
        let snap = TreeSnapshot {
            root_channels: vec![ChannelNode {
                channel: Channel {
                    channel_id: 42,
                    ..Channel::default()
                },
                clients: vec![ClientInfo {
                    client_id: id.to_owned(),
                    channel_id: 42,
                    ..ClientInfo::default()
                }],
                ..ChannelNode::default()
            }],
            ..TreeSnapshot::default()
        };
        conn.queue_frame(&Frame::new(
            MSG_SNAPSHOT.raw(),
            serde_json::to_vec(&snap).unwrap(),
        ));
    }
    wait_for_role_membership(&mut c, "self", 42).expect("membership");
    assert_eq!(conn.remaining_input(), 0);
    assert!(conn.deadline_is_none());
    assert_eq!(c.scope_latest.get(&42), Some(&7));

    conn.queue_msg(
        MSG_ERROR,
        &WireError {
            code: 4,
            message: "private".to_owned(),
            ..WireError::default()
        },
    );
    let err = wait_for_role_membership(&mut c, "self", 42).expect_err("rejected");
    assert!(!err.contains("private"));
}

#[test]
fn test_e2e_role_query_json_requires_acknowledged_single_result() {
    let want = serde_json::json!({ "value": "space slash / backslash \\ newline\n tab\t |" });
    let payload = serde_json::to_string(&want).unwrap();
    let cases = [
        (
            "success",
            format!("data={}\nerror id=0 msg=ok\n", escape_e2e_query(&payload)),
            true,
        ),
        (
            "rejected",
            format!(
                "data={}\nerror id=2568 msg=denied\n",
                escape_e2e_query(&payload)
            ),
            false,
        ),
        (
            "duplicate",
            "data={}\ndata={}\nerror id=0 msg=ok\n".to_owned(),
            false,
        ),
        (
            "invalid JSON",
            "data=not-json\nerror id=0 msg=ok\n".to_owned(),
            false,
        ),
    ];
    for (name, response, ok) in cases {
        let conn = SharedBuf::new();
        conn.push_input(response.as_bytes());
        let mut q = QuerySession::from_stream(Box::new(conn));
        let res: Result<serde_json::Value, String> =
            e2e_query_json(&mut q, "rolechange", Some(&want));
        assert_eq!(res.is_ok(), ok, "case {name}");
        if ok {
            assert_eq!(res.unwrap(), want);
        }
    }
}

#[test]
fn test_e2e_read_of_type_rejects_server_errors_immediately() {
    let mut conn = SharedBuf::new();
    conn.queue_msg(
        MSG_ERROR,
        &WireError {
            code: 4,
            message: "private".to_owned(),
            ..WireError::default()
        },
    );
    let err =
        read_of_type_raw(&mut conn, MSG_ROLE_STATE, Duration::from_secs(1)).expect_err("rejection");
    assert!(err.contains("code=4"));
    assert!(!err.contains("private"));
    assert!(conn.deadline_is_none());
}

#[test]
fn test_e2e_query_response_limit_counts_raw_carriage_returns() {
    let conn = SharedBuf::new();
    let cr_chunk = "\r".repeat(4 << 20);
    for _ in 0..2 {
        conn.push_input(cr_chunk.as_bytes());
        conn.push_input(b"\n");
    }
    conn.push_input(b"error id=0 msg=ok\n");
    let mut q = QuerySession::from_stream(Box::new(conn));
    let err = q
        .cmd("rolelist")
        .expect_err("must enforce 8 MiB raw byte cap");
    assert!(err.contains("response exceeds limit"), "err={err}");
}

// --- role_scenarios_test.go ---

#[test]
fn test_role_scenario_preflight_rejects_unsafe_identities_before_writes() {
    let cases = [
        (
            "same identifiers",
            "role scenarios require two distinct test account unique IDs",
        ),
        (
            "not owner",
            "role scenarios require the actual server owner as the Query actor",
        ),
        (
            "missing member",
            "exact test account unique ID was not found",
        ),
        ("ambiguous member", "member lookup is stale or incomplete"),
        ("stale member", "member lookup is stale or incomplete"),
        (
            "owner target",
            "role scenarios require unassigned non-owner test accounts without role-management authority",
        ),
        (
            "assigned target",
            "role scenarios require unassigned non-owner test accounts without role-management authority",
        ),
    ];

    let build_fixture = |actor_id: i64, alice_page: &MemberPage| -> SharedBuf {
        let conn = SharedBuf::new();
        let state = RoleState {
            actor_id,
            policy: RolePolicy {
                revision: 7,
                owner_id: 1,
                everyone_id: 10,
                roles: vec![Role {
                    id: 10,
                    name: "@everyone".to_owned(),
                    ..Role::default()
                }],
                ..RolePolicy::default()
            },
            ..RoleState::default()
        };
        conn.queue_query_result(&state);

        let alice_json = serde_json::to_string(alice_page).unwrap();
        conn.push_input(
            format!(
                "data={}\nerror id=0 msg=ok\n",
                escape_e2e_query(&alice_json)
            )
            .as_bytes(),
        );

        let bob_page = MemberPage {
            revision: 7,
            entries: vec![MemberIdentity {
                user_id: 3,
                unique_id: "bob".to_owned(),
                manageable: true,
                ..MemberIdentity::default()
            }],
            more: false,
        };
        let bob_json = serde_json::to_string(&bob_page).unwrap();
        conn.push_input(
            format!("data={}\nerror id=0 msg=ok\n", escape_e2e_query(&bob_json)).as_bytes(),
        );
        conn
    };

    // Valid fixture control: must succeed with no mutation commands written.
    let valid_alice = MemberPage {
        revision: 7,
        entries: vec![MemberIdentity {
            user_id: 2,
            unique_id: "alice".to_owned(),
            manageable: true,
            ..MemberIdentity::default()
        }],
        more: false,
    };
    let valid_conn = build_fixture(1, &valid_alice);
    let scenario = prepare_role_scenario(
        QuerySession::from_stream(Box::new(valid_conn.clone())),
        "alice",
        "bob",
    )
    .expect("valid preflight fixture must succeed");
    assert_eq!(scenario.owner_id, 1);
    assert_eq!(scenario.revision, 7);
    assert_eq!(scenario.alice.user_id, 2);
    assert_eq!(scenario.bob.user_id, 3);
    let valid_out = valid_conn.output_string();
    assert!(!valid_out.contains("rolechange") && !valid_out.contains("channelchange"));

    for (kind, want_err) in cases {
        let mut page = valid_alice.clone();
        match kind {
            "missing member" => page.entries[0].unique_id = "someone-else".to_owned(),
            "ambiguous member" => page.more = true,
            "stale member" => page.revision = 6,
            "owner target" => page.entries[0].user_id = 1,
            "assigned target" => page.entries[0].role_ids = vec![20],
            _ => {}
        }
        let actor_id = if kind == "not owner" { 2 } else { 1 };
        let conn = build_fixture(actor_id, &page);

        let bob = if kind == "same identifiers" {
            "alice"
        } else {
            "bob"
        };
        let q = QuerySession::from_stream(Box::new(conn.clone()));
        let err = match prepare_role_scenario(q, "alice", bob) {
            Ok(_) => panic!("unsafe fixture accepted: {kind}"),
            Err(e) => e,
        };
        assert_eq!(err, want_err, "case {kind}");
        let out = conn.output_string();
        assert!(!out.contains("rolechange") && !out.contains("channelchange"));
    }
}

#[test]
fn test_role_scenario_stops_after_uncertain_or_pending_commit() {
    for kind in [
        "pending",
        "wrong revision",
        "missing role id",
        "existing role id",
        "transport failure",
    ] {
        let conn = SharedBuf::new();
        let mut s = RoleScenario {
            query: QuerySession::from_stream(Box::new(conn.clone())),
            revision: 7,
            owner_id: 1,
            alice: MemberIdentity::default(),
            bob: MemberIdentity::default(),
            halted: false,
            role_ids: HashSet::from([10]),
            channel_ids: HashSet::new(),
        };
        let mut result = RoleChangeResult {
            revision: 8,
            created_role_id: 50,
            enforcement_pending: false,
        };
        match kind {
            "pending" => result.enforcement_pending = true,
            "wrong revision" => result.revision = 9,
            "missing role id" => result.created_role_id = 0,
            "existing role id" => result.created_role_id = 10,
            _ => {}
        }
        if kind != "transport failure" {
            conn.queue_query_result(&result);
        }
        assert!(
            s.change_role(RoleChange {
                kind: RoleChangeKind::ROLE_CREATE,
                role: Role {
                    name: "test".to_owned(),
                    ..Role::default()
                },
                ..RoleChange::default()
            })
            .is_err(),
            "{kind}"
        );
        let before = conn.output_string();
        assert!(
            s.change_role(RoleChange {
                kind: RoleChangeKind::ROLE_DELETE,
                role_id: 50,
                ..RoleChange::default()
            })
            .is_err()
        );
        assert_eq!(conn.output_string(), before, "retried write after {kind}");
    }
}

#[test]
fn test_role_scenario_stops_after_invalid_channel_commit() {
    for kind in [
        "pending",
        "wrong revision",
        "missing channel id",
        "existing channel id",
        "transport failure",
    ] {
        let conn = SharedBuf::new();
        let mut s = RoleScenario {
            query: QuerySession::from_stream(Box::new(conn.clone())),
            revision: 7,
            owner_id: 1,
            alice: MemberIdentity::default(),
            bob: MemberIdentity::default(),
            halted: false,
            role_ids: HashSet::new(),
            channel_ids: HashSet::from([10]),
        };
        let mut result = RoleChannelResult {
            revision: 8,
            channel_id: 50,
            enforcement_pending: false,
        };
        match kind {
            "pending" => result.enforcement_pending = true,
            "wrong revision" => result.revision = 9,
            "missing channel id" => result.channel_id = 0,
            "existing channel id" => result.channel_id = 10,
            _ => {}
        }
        if kind != "transport failure" {
            conn.queue_query_result(&result);
        }
        assert!(
            s.change_channel(RoleChannelChange {
                kind: ChannelChangeKind::CREATE,
                ..RoleChannelChange::default()
            })
            .is_err(),
            "{kind}"
        );
        let before = conn.output_string();
        assert!(
            s.change_channel(RoleChannelChange {
                kind: ChannelChangeKind::DELETE,
                channel_id: 50,
                ..RoleChannelChange::default()
            })
            .is_err()
        );
        assert_eq!(conn.output_string(), before, "retried write after {kind}");
    }
}

#[test]
fn test_role_scenario_does_not_delete_unverified_create() {
    for kind in ["role", "channel"] {
        let conn = SharedBuf::new();
        let mut s = RoleScenario {
            query: QuerySession::from_stream(Box::new(conn.clone())),
            revision: 7,
            owner_id: 1,
            alice: MemberIdentity::default(),
            bob: MemberIdentity::default(),
            halted: false,
            role_ids: HashSet::new(),
            channel_ids: HashSet::new(),
        };
        if kind == "role" {
            conn.queue_query_result(&RoleChangeResult {
                revision: 8,
                created_role_id: 50,
                enforcement_pending: false,
            });
            conn.queue_query_result(&RoleState {
                actor_id: 1,
                policy: RolePolicy {
                    revision: 8,
                    owner_id: 1,
                    roles: vec![Role {
                        id: 50,
                        name: "unrelated".to_owned(),
                        ..Role::default()
                    }],
                    ..RolePolicy::default()
                },
                ..RoleState::default()
            });
            assert!(check_role_lifecycle(&mut s).is_err());
        } else {
            conn.queue_query_result(&RoleState {
                actor_id: 1,
                policy: RolePolicy {
                    revision: 7,
                    owner_id: 1,
                    everyone_id: 10,
                    ..RolePolicy::default()
                },
                ..RoleState::default()
            });
            conn.queue_query_result(&RoleChannelState {
                revision: 7,
                everyone_id: 10,
                can_create_permanent: true,
                can_manage_access: true,
                ..RoleChannelState::default()
            });
            conn.queue_query_result(&RoleChannelResult {
                revision: 8,
                channel_id: 50,
                enforcement_pending: false,
            });
            conn.queue_query_result(&RoleChannelState {
                revision: 8,
                channel_id: 50,
                settings: RoleChannelSettings {
                    name: "unrelated".to_owned(),
                    ..RoleChannelSettings::default()
                },
                ..RoleChannelState::default()
            });
            assert!(check_role_channel_lifecycle(&mut s).is_err());
        }
        let out = conn.output_string();
        assert!(
            !out.contains("role_delete") && !out.contains("channel_delete"),
            "cleanup targeted unverified {kind}: {out}"
        );
    }
}

#[test]
fn test_scope_and_dm_crypto_roundtrip() {
    let key = random_bytes::<32>().unwrap();
    let blob = e2e_seal_scope("hello scope", &key).unwrap();
    assert_eq!(
        noxa_cmd_e2e::e2e_open_scope(&blob, &key).unwrap(),
        "hello scope"
    );

    let (pub_a, priv_a) = noxa_cmd_e2e::nacl::generate_keypair().unwrap();
    let (pub_b, priv_b) = noxa_cmd_e2e::nacl::generate_keypair().unwrap();
    let dm = noxa_cmd_e2e::e2e_seal_dm("hello dm", &pub_b, &priv_a).unwrap();
    assert_eq!(
        noxa_cmd_e2e::e2e_open_dm(&dm, &pub_a, &priv_b).unwrap(),
        "hello dm"
    );
    assert!(noxa_cmd_e2e::e2e_open_dm(&dm, &pub_b, &priv_b).is_err());
    let _ = HashMap::<i64, i64>::new();
}

#[test]
fn test_server_name_for_host_rejects_invalid_names() {
    assert!(server_name_for_host("bad_host").is_err());
    assert!(server_name_for_host("[fe80::1%eth0]").is_err());
    assert!(server_name_for_host("").is_err());
    assert!(server_name_for_host("localhost").is_ok());
    assert!(server_name_for_host("::1").is_ok());
    assert!(server_name_for_address("[::1]:12337").is_ok());

    let mode = ControlTlsMode {
        verify: true,
        ..ControlTlsMode::default()
    };
    assert!(control_tls_config("bad_host:12333", &mode).is_err());
}

#[test]
fn test_tcp_control_stream_absolute_deadline_and_slow_drip() {
    // Part 1: Already-expired deadline fails immediately with TimedOut.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = thread::spawn(move || {
        let (_sock, _) = listener.accept().expect("accept");
        thread::sleep(Duration::from_secs(2));
    });
    let tcp = TcpStream::connect(addr).expect("connect");
    let mut stream = TcpControlStream::new(tcp);
    stream
        .set_read_deadline(Some(Instant::now() - Duration::from_millis(10)))
        .expect("set deadline");
    let start = Instant::now();
    let mut buf = [0u8; 8];
    let err = stream
        .read(&mut buf)
        .expect_err("expired deadline must fail");
    assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    assert!(start.elapsed() < Duration::from_millis(100));
    drop(stream);

    // Part 2: Slow-drip peer (1 byte every 30ms) hits a 100ms absolute deadline cleanly.
    let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind2");
    let addr2 = listener2.local_addr().expect("addr2");
    let srv2 = thread::spawn(move || {
        let (mut sock, _) = listener2.accept().expect("accept2");
        for _ in 0..30 {
            if sock.write_all(b"a").is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(30));
        }
    });
    let tcp2 = TcpStream::connect(addr2).expect("connect2");
    let mut lr = LineReader::new(Box::new(TcpControlStream::new(tcp2)));
    let start2 = Instant::now();
    let err2 = lr
        .read_line(Duration::from_millis(100))
        .expect_err("slow drip must hit 100ms absolute deadline");
    let elapsed2 = start2.elapsed();
    assert!(
        elapsed2 >= Duration::from_millis(80) && elapsed2 < Duration::from_millis(500),
        "slow drip elapsed={elapsed2:?} err={err2}"
    );
    drop(lr);
    let _ = srv2.join();
    drop(srv);

    // Part 3: Buffered LineReader preserves unread tail bytes and counts \r accurately.
    let conn = SharedBuf::new();
    conn.push_input(b"first\r\nsecond\r\n");
    let mut lr = LineReader::new(Box::new(conn));
    assert_eq!(lr.read_line(Duration::from_secs(1)).unwrap(), "first");
    assert_eq!(lr.read_bytes, 7);
    assert_eq!(lr.read_line(Duration::from_secs(1)).unwrap(), "second");
    assert_eq!(lr.read_bytes, 15);
}

#[test]
fn test_parse_http_target_ipv6_not_double_bracketed() {
    let (https, authority, path) =
        parse_http_target("http://[::1]:12337/healthz").expect("parse ipv6 http");
    assert!(!https);
    assert_eq!(authority, "[::1]:12337");
    assert_eq!(path, "/healthz");

    let (https2, authority2, path2) =
        parse_http_target("https://[::1]/readyz?v=1").expect("parse ipv6 https");
    assert!(https2);
    assert_eq!(authority2, "[::1]:443");
    assert_eq!(path2, "/readyz?v=1");
    assert!(server_name_for_address(&authority2).is_ok());
}

#[test]
fn test_nacl_and_fetch_pub_reject_low_order_keys() {
    let (pub_k, priv_k) = generate_keypair().expect("keypair");
    let zero_key = [0u8; 32];
    let mut low_order_one = [0u8; 32];
    low_order_one[0] = 1;
    let nonce = [9u8; 24];

    assert!(box_precompute(&zero_key, &priv_k).is_none());
    assert!(box_precompute(&low_order_one, &priv_k).is_none());
    assert!(box_seal(b"msg", &nonce, &zero_key, &priv_k).is_err());
    assert!(box_seal_anonymous(b"msg", &zero_key).is_err());
    assert!(e2e_seal_dm("dm", &zero_key, &priv_k).is_err());
    assert!(box_open(&[0u8; 32], &nonce, &zero_key, &priv_k).is_none());

    let mut fake_anon = vec![0u8; 64];
    fake_anon[..32].copy_from_slice(&zero_key);
    assert!(box_open_anonymous(&fake_anon, &pub_k, &priv_k).is_none());

    let conn = SharedBuf::new();
    conn.queue_msg(
        noxa_netproto::MSG_KEY_RESPONSE,
        &noxa_netproto::KeyResponse {
            unique_id: "peer".to_owned(),
            public_key: STANDARD.encode(zero_key),
            ..noxa_netproto::KeyResponse::default()
        },
    );
    let mut cl = Client::new(Box::new(conn), "self".to_owned()).expect("client");
    assert!(
        fetch_pub(&mut cl, "peer").is_err(),
        "fetch_pub must reject all-zero Curve25519 key"
    );
}

#[test]
fn test_download_file_enforces_size_cap() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let srv = thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept");
        let _init = read_frame(&mut sock).expect("read FT_INIT");
        let chunk = vec![0xABu8; 256 * 1024];
        let frames_needed = (MAX_DOWNLOAD_FILE_BYTES / chunk.len()) + 2;
        for _ in 0..frames_needed {
            if write_frame(&mut sock, &Frame::new(FT_CHUNK, chunk.clone())).is_err() {
                break;
            }
        }
    });

    let init = FileTransferInitResponse {
        transfer_id: "t1".to_owned(),
        token: "tok".to_owned(),
        tls: false,
        ..FileTransferInitResponse::default()
    };
    let err = download_file(&addr, &init).expect_err("oversized download must fail");
    assert!(err.contains("maximum size limit"), "got {err}");
    let _ = srv.join();
}

#[test]
fn test_split_host_port_and_go_int_parsing() {
    assert!(split_host_port("127.0.0.1:").is_err());
    assert!(split_host_port("[::1]:").is_err());
    assert_eq!(split_host_port(":12333").unwrap(), ("", "12333"));
    assert_eq!(split_host_port("[::1]:12333").unwrap(), ("::1", "12333"));

    for (raw, want) in [
        ("+1", 1),
        ("0x1", 1),
        ("0100", 64),
        ("0o100", 64),
        ("0b1000_0000", 128),
        ("65_536", 65536),
        ("0x_100", 256),
        ("-9223372036854775808", i64::MIN),
        ("9223372036854775807", i64::MAX),
    ] {
        let args = vec!["-file-payload".to_owned(), raw.to_owned()];
        match parse_args(&args).expect(raw) {
            ParsedArgs::Run { options, .. } => assert_eq!(options.file_payload, want, "raw={raw}"),
            ParsedArgs::Help => panic!("unexpected help"),
        }
    }
    for bad in [
        "_10", "10_", "1__0", "0x", "0x_", "++1", "+-1", "-+1", "--1", "0x+1", "0x-1", "0b+1",
        "0o+1",
    ] {
        let args = vec!["-file-payload".to_owned(), bad.to_owned()];
        let err = parse_args(&args).expect_err(&format!("expected syntax error for {bad}"));
        assert!(err.ends_with(": parse error"), "raw={bad} err={err}");
    }
    for overflow in [
        "9223372036854775808",
        "-9223372036854775809",
        "99999999999999999999999999",
    ] {
        let args = vec!["-file-payload".to_owned(), overflow.to_owned()];
        let err = parse_args(&args).expect_err(&format!("expected range error for {overflow}"));
        assert!(
            err.ends_with(": value out of range"),
            "raw={overflow} err={err}"
        );
    }
}

#[test]
fn test_http_get_from_synchronous_context() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept");
        let mut req_buf = [0u8; 512];
        let _ = sock.read(&mut req_buf);
        let _ =
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        let _ = sock.flush();
    });

    let (status, body) =
        http_get(&format!("http://{addr}/healthz")).expect("sync http_get must not panic");
    assert_eq!(status, 200);
    assert_eq!(body, "ok");
    srv.join().expect("server thread");
}

#[test]
fn test_tls_control_stream_and_handshake_enforce_absolute_deadline_on_fragmented_reads() {
    let dir = std::env::temp_dir().join(format!("noxa-e2e-tls-dl-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (cert, fingerprint) = noxa_tlscert::ensure(&dir, None, None, &["localhost"]).expect("cert");

    // Part 1: Fragmented TLS record trickled 1 byte every 25ms must hit a 120ms
    // absolute deadline instead of resetting the relative timeout on each read.
    let client_cfg = fingerprint_verified_tls_config(&fingerprint).expect("client cfg");
    let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .with_no_client_auth()
        .with_single_cert(cert.chain.clone(), cert.key.clone_key())
        .expect("server cert");

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    let srv = thread::spawn(move || {
        let (mut sock, _) = listener.accept().expect("accept");
        let mut conn = ServerConnection::new(Arc::new(server_cfg)).expect("server conn");
        conn.complete_io(&mut sock).expect("server handshake");
        conn.writer()
            .write_all(&[0x5Au8; 256])
            .expect("encrypt payload");
        let mut record_bytes = Vec::new();
        conn.write_tls(&mut record_bytes).expect("write_tls");
        assert!(record_bytes.len() > 40);
        for chunk in record_bytes.chunks(1) {
            if sock.write_all(chunk).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    });

    let tcp = TcpStream::connect(addr).expect("connect");
    let mut sock = DeadlineTcpStream::new(tcp);
    let mut client_conn = rustls::ClientConnection::new(
        Arc::new(client_cfg),
        server_name_for_address(&addr.to_string()).expect("server name"),
    )
    .expect("client conn");
    complete_tls_handshake(
        &mut client_conn,
        &mut sock,
        Instant::now() + Duration::from_secs(5),
    )
    .expect("client handshake");
    let mut tls = TlsControlStream::new(StreamOwned::new(client_conn, sock));
    tls.set_read_deadline(Some(Instant::now() + Duration::from_millis(120)))
        .expect("set deadline");
    let start = Instant::now();
    let mut out = [0u8; 256];
    let err = tls
        .read(&mut out)
        .expect_err("slow fragmented TLS record must time out at absolute deadline");
    let elapsed = start.elapsed();
    assert!(
        matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        "unexpected error kind: {err}"
    );
    assert!(
        elapsed >= Duration::from_millis(80) && elapsed < Duration::from_millis(600),
        "fragmented TLS read elapsed={elapsed:?}"
    );
    let _ = tls.close();
    let _ = srv.join();

    // Part 2: Slow fragmented TLS handshake trickled 1 byte every 25ms must hit
    // the 120ms absolute handshake deadline.
    let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind2");
    let addr2 = listener2.local_addr().expect("addr2");
    let srv2 = thread::spawn(move || {
        let (mut sock, _) = listener2.accept().expect("accept2");
        let mut req = [0u8; 512];
        let _ = sock.read(&mut req);
        // Header claims a 200-byte handshake record, dripped 1 byte at a time.
        let mut bogus = vec![0x16u8, 0x03, 0x03, 0x00, 200];
        bogus.extend_from_slice(&[0x02u8; 200]);
        for chunk in bogus.chunks(1) {
            if sock.write_all(chunk).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
    });

    let client_cfg2 = fingerprint_verified_tls_config(&fingerprint).expect("client cfg2");
    let tcp2 = TcpStream::connect(addr2).expect("connect2");
    let mut sock2 = DeadlineTcpStream::new(tcp2);
    let mut client_conn2 = rustls::ClientConnection::new(
        Arc::new(client_cfg2),
        server_name_for_address(&addr2.to_string()).expect("server name2"),
    )
    .expect("client conn2");
    let start2 = Instant::now();
    let err2 = complete_tls_handshake(
        &mut client_conn2,
        &mut sock2,
        Instant::now() + Duration::from_millis(120),
    )
    .expect_err("slow fragmented handshake must time out");
    let elapsed2 = start2.elapsed();
    assert!(err2.contains("timeout"), "err2={err2}");
    assert!(
        elapsed2 >= Duration::from_millis(80) && elapsed2 < Duration::from_millis(600),
        "fragmented handshake elapsed={elapsed2:?}"
    );
    let _ = sock2.shutdown(std::net::Shutdown::Both);
    let _ = srv2.join();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_control_tls_config_rejects_whitespace_fingerprint() {
    let ws = ControlTlsMode {
        pin: "   ".to_owned(),
        ..ControlTlsMode::default()
    };
    let err = match control_tls_config("127.0.0.1:12333", &ws) {
        Ok(_) => panic!("whitespace fingerprint must not fall back to plaintext"),
        Err(e) => e,
    };
    assert!(err.contains("32 SHA-256 bytes"), "err={err}");

    let conflict = ControlTlsMode {
        verify: true,
        pin: " ".to_owned(),
        insecure: false,
    };
    let err2 = match control_tls_config("127.0.0.1:12333", &conflict) {
        Ok(_) => panic!("whitespace fingerprint + -tls must fail as conflicting modes"),
        Err(e) => e,
    };
    assert!(err2.contains("choose only one"), "err2={err2}");

    let padded = ControlTlsMode {
        pin: format!("  {}  ", "ab".repeat(32)),
        ..ControlTlsMode::default()
    };
    assert!(
        control_tls_config("127.0.0.1:12333", &padded)
            .expect("padded fingerprint accepted")
            .is_some()
    );
}

#[test]
fn test_check_udp_prefers_ipv4_and_retries_across_addresses() {
    let server = UdpSocket::bind("127.0.0.1:0").expect("bind udp");
    server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let server_addr = server.local_addr().expect("addr");
    let srv = thread::spawn(move || {
        let mut buf = [0u8; 16];
        for _ in 0..2 {
            if let Ok((n, peer)) = server.recv_from(&mut buf)
                && n >= 1
                && buf[0] == noxa_netproto::UDP_MSG_PING
            {
                let _ = server.send_to(&[noxa_netproto::UDP_MSG_PONG], peer);
            }
        }
    });

    // IPv6 listed before IPv4: IPv4 preference probes the IPv4 server first and succeeds.
    let ipv6_unused = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), server_addr.port());
    check_udp_addrs(&[ipv6_unused, server_addr], Duration::from_secs(1))
        .expect("IPv4-first probe must succeed when ::1 appears before 127.0.0.1");

    // Closed IPv4 address followed by working IPv4 server: retries and succeeds.
    let dead_sock = UdpSocket::bind("127.0.0.1:0").expect("bind dead");
    let dead_addr = dead_sock.local_addr().expect("dead addr");
    drop(dead_sock);
    check_udp_addrs(&[dead_addr, server_addr], Duration::from_secs(1))
        .expect("probe must retry next address after failure");

    srv.join().expect("udp server");

    // Wrong reply byte fails immediately with protocol mismatch.
    let bad_server = UdpSocket::bind("127.0.0.1:0").expect("bind bad udp");
    bad_server
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    let bad_addr = bad_server.local_addr().expect("bad addr");
    let bad_srv = thread::spawn(move || {
        let mut buf = [0u8; 16];
        if let Ok((_, peer)) = bad_server.recv_from(&mut buf) {
            let _ = bad_server.send_to(&[0xFF], peer);
        }
    });
    let err =
        check_udp_addrs(&[bad_addr], Duration::from_secs(1)).expect_err("non-pong reply must fail");
    assert!(err.contains("want pong"), "err={err}");
    bad_srv.join().expect("bad udp server");
}
