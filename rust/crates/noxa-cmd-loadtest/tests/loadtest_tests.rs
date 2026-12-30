use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use noxa_broadcast::{ChannelNode, ClientInfo, TreeSnapshot};
use noxa_cmd_loadtest::nacl::{
    box_open, box_open_anonymous, box_precompute, box_seal, box_seal_anonymous, generate_keypair,
    random_bytes,
};
use noxa_cmd_loadtest::{
    ControlWriter, FrameReader, LoadChat, Options, ParsedArgs, ProtocolError, Stats,
    answer_renegotiation, await_role_join_with_timeouts, control_tls_config,
    fingerprint_verified_tls_config, parse_args, read_frame_async, read_of_type,
    read_rtp_identifiers, read_webrtc_answer, run, server_name_for_host, simulate_client,
    split_host_port, start_opus_publisher, validate_cli_options, verify_pinned_certs,
    write_frame_async,
};
use noxa_config::GoDuration;
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, Authenticate, ChannelJoined, ChannelKey,
    ChatBroadcast, ChatSend, Error as WireError, Frame, IceServer, JoinChannel, MSG_AUTH_RESPONSE,
    MSG_AUTHENTICATE, MSG_CHANNEL_JOINED, MSG_CHANNEL_KEY, MSG_CHAT_SEND, MSG_ERROR, MSG_EVENT,
    MSG_JOIN_CHANNEL, MSG_SNAPSHOT, MSG_WEBRTC_ANSWER, MSG_WEBRTC_OFFER, MessageType, WebRTCAnswer,
    WebRTCOffer, WireEncode, decode, encode,
};
use noxa_state::Channel;
use noxa_webrtc::{Engine, MIME_TYPE_OPUS, NetworkConfig, RtpCodecCapability, SignalingState};
use rustls::ServerConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, broadcast, watch};
use tokio_rustls::{TlsAcceptor, TlsConnector};

async fn send_msg<W: tokio::io::AsyncWrite + Unpin, T: WireEncode>(
    w: &mut W,
    mt: MessageType,
    msg: &T,
) -> Result<(), ProtocolError> {
    let f = encode(mt, msg).map_err(|e| ProtocolError::Message(e.to_string()))?;
    write_frame_async(w, &f).await
}

fn sealed_key(chat: &LoadChat, key_id: u32) -> ChannelKey {
    let raw = random_bytes::<32>().expect("random");
    let sealed = box_seal_anonymous(&raw, chat.public_key()).expect("seal");
    ChannelKey {
        channel_id: 0,
        key_id,
        sealed_key: STANDARD.encode(sealed),
    }
}

#[test]
fn test_read_rtp_identifiers() {
    let data = [0x01u8, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a];
    let (seq, ts, ssrc) = read_rtp_identifiers(&data[..]).expect("read_rtp_identifiers");
    assert_eq!((seq, ts, ssrc), (0x0102, 0x03040506, 0x0708090a));
}

#[test]
fn test_control_tls_config_restricts_insecure_mode() {
    let remote = Options {
        addr: "192.0.2.1:12333".to_owned(),
        tls_insecure: true,
        ..Options::default()
    };
    assert!(control_tls_config(&remote).is_err());

    let local = Options {
        addr: "127.0.0.1:12333".to_owned(),
        tls_insecure: true,
        ..Options::default()
    };
    let cfg = control_tls_config(&local)
        .expect("loopback -tls-insecure")
        .expect("TLS enabled");
    assert!(cfg.insecure_loopback);
}

#[test]
fn test_pinned_tls_config_verifies_exact_certificate() {
    let dir = std::env::temp_dir().join(format!("noxa-lt-pin-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (cert, fingerprint) = noxa_tlscert::ensure(&dir, None, None, &["localhost"]).expect("cert");
    let leaf = cert.chain[0].as_ref();

    let expected = noxa_cmd_loadtest::parse_tls_fingerprint(&fingerprint).expect("parse pin");
    verify_pinned_certs(&expected, &fingerprint, &[leaf]).expect("matching cert accepted");

    let wrong_str = format!("{}00", "00:".repeat(31));
    let wrong = noxa_cmd_loadtest::parse_tls_fingerprint(&wrong_str).expect("parse wrong");
    let err = verify_pinned_certs(&wrong, &wrong_str, &[leaf]).expect_err("wrong cert rejected");
    assert!(err.contains("TLS fingerprint ="));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_pinned_tls_handshake() {
    let dir = std::env::temp_dir().join(format!("noxa-lt-hs-{}", std::process::id()));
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

        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
        let srv = tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept");
            acceptor.accept(sock).await
        });

        let client_tcp = TcpStream::connect(addr).await.expect("connect");
        let connector = TlsConnector::from(Arc::new(client_cfg));
        let server_name = noxa_cmd_loadtest::tls::server_name_for_address(&addr.to_string())
            .expect("server name");
        let res = connector.connect(server_name, client_tcp).await;
        if want_err {
            let err = res.expect_err(name);
            assert!(
                err.to_string().contains("TLS fingerprint ="),
                "{name}: unexpected error {err}"
            );
        } else {
            res.expect(name);
            srv.await.expect("join").expect("server handshake");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn test_result_rejects_incomplete_load() {
    let cases = [
        ("success", 3, 3, 3, 0, 0, 0, 3, 3, false),
        ("connect_failure", 2, 2, 2, 1, 0, 0, 2, 2, true),
        ("observed_auth_failure", 3, 2, 2, 0, 1, 0, 2, 2, true),
        ("webrtc_failure", 3, 3, 2, 0, 0, 1, 2, 2, true),
        ("clients_never_started", 2, 2, 2, 0, 0, 0, 2, 2, true),
        ("sender_only_evidence", 3, 3, 3, 0, 0, 0, 3, 0, true),
        ("one_receiver_missing", 3, 3, 3, 0, 0, 0, 3, 2, true),
        ("one_sender_missing", 3, 3, 3, 0, 0, 0, 2, 3, true),
    ];
    for (name, connects, auth, media, cf, af, mf, senders, receivers, want_err) in cases {
        let st = Stats::new();
        st.connects_ok.store(connects, Ordering::Relaxed);
        st.auth_ok.store(auth, Ordering::Relaxed);
        st.chat_participants.store(auth, Ordering::Relaxed);
        st.webrtc_ok.store(media, Ordering::Relaxed);
        st.connects_fail.store(cf, Ordering::Relaxed);
        st.auth_fail.store(af, Ordering::Relaxed);
        st.webrtc_fail.store(mf, Ordering::Relaxed);
        for i in 0..senders {
            st.record_sent_rtp(i);
        }
        for i in 0..receivers {
            st.record_received_rtp(i);
        }
        let opts = Options {
            clients: 3,
            webrtc: true,
            channel: 1,
            ..Options::default()
        };
        assert_eq!(st.result(&opts).is_err(), want_err, "case {name}");
    }
}

#[test]
fn test_receiver_evidence_counts_actual_packets_per_client() {
    let st = Stats::new();
    st.record_received_rtp(0);
    st.record_received_rtp(0);
    st.record_received_rtp(1);
    assert_eq!(st.rtp_recv.load(Ordering::Relaxed), 3);
    assert_eq!(st.rtp_receivers.load(Ordering::Relaxed), 2);
}

#[test]
fn test_result_rejects_premature_control_session_failure() {
    let st = Stats::new();
    st.connects_ok.store(1, Ordering::Relaxed);
    st.auth_ok.store(1, Ordering::Relaxed);
    st.chat_participants.store(1, Ordering::Relaxed);
    let opts = Options {
        clients: 1,
        ..Options::default()
    };
    st.result(&opts)
        .expect("healthy confirmed session must pass before session_fail is set");
    st.session_fail.store(1, Ordering::Relaxed);
    let err = st
        .result(&opts)
        .expect_err("session_fail must reject even with chat_participants == clients");
    assert!(err.contains("control sessions failed"), "err={err}");
}

#[test]
fn test_auth_failure_diagnostics_bound_and_classify_transport_errors() {
    let st = Stats::new();
    st.record_auth_failure(0, "read", Some(&ProtocolError::Timeout));
    st.record_auth_failure(
        1,
        "write",
        Some(&ProtocolError::Message(
            "credential-secret peer-controlled-error".to_owned(),
        )),
    );
    st.record_auth_failure(
        1,
        "read",
        Some(&ProtocolError::Message(
            "duplicate should not add output".to_owned(),
        )),
    );
    assert_eq!(
        st.auth_failure(0).expect("client 0").to_string(),
        "stage=read category=timeout"
    );
    assert_eq!(
        st.auth_failure(1).expect("client 1").to_string(),
        "stage=write category=transport"
    );
    assert_eq!(st.auth_fail.load(Ordering::Relaxed), 2);
}

#[tokio::test]
async fn test_read_of_type_returns_server_error_immediately() {
    let (mut server, mut client) = tokio::io::duplex(4096);
    let sensitive = "peer-password-secret-must-not-appear";
    tokio::spawn(async move {
        let _ = send_msg(
            &mut server,
            MSG_ERROR,
            &WireError {
                code: 5,
                message: sensitive.to_owned(),
                ..WireError::default()
            },
        )
        .await;
    });
    let started = Instant::now();
    let err = read_of_type(
        &mut client,
        MSG_AUTH_RESPONSE,
        Duration::from_secs(5),
        |_| Ok(()),
    )
    .await
    .expect_err("expected server rejection");
    assert!(err.to_string().contains("code=5"));
    assert!(!err.to_string().contains(sensitive));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[tokio::test]
async fn test_read_of_type_preserves_requested_error_frame() {
    let (mut server, mut client) = tokio::io::duplex(4096);
    tokio::spawn(async move {
        let _ = send_msg(
            &mut server,
            MSG_ERROR,
            &WireError {
                code: 4,
                ..WireError::default()
            },
        )
        .await;
    });
    let frame = read_of_type(&mut client, MSG_ERROR, Duration::from_secs(1), |_| Ok(()))
        .await
        .expect("requested error frame");
    assert_eq!(frame.msg_type, MSG_ERROR.raw());
}

#[tokio::test]
async fn test_simulate_client_records_safe_auth_failures() {
    let cases: &[(&str, Option<Frame>, &str)] = &[
        (
            "server rejection",
            Some(Frame::new(
                MSG_ERROR.raw(),
                br#"{"code":5,"message":"peer-secret"}"#.to_vec(),
            )),
            "stage=read category=server_error server_code=5",
        ),
        (
            "auth rejection",
            Some(Frame::new(
                MSG_AUTH_RESPONSE.raw(),
                br#"{"ok":false,"reason":"peer-secret"}"#.to_vec(),
            )),
            "stage=rejected category=rejected",
        ),
        (
            "incompatible authorization model",
            Some(Frame::new(
                MSG_AUTH_RESPONSE.raw(),
                br#"{"ok":false,"authorization_model":"roles-v2","reason":"peer-secret"}"#.to_vec(),
            )),
            "stage=model category=authorization_model_mismatch",
        ),
        (
            "malformed authentication",
            Some(Frame::new(MSG_AUTH_RESPONSE.raw(), b"peer-secret".to_vec())),
            "stage=decode category=malformed_response",
        ),
        (
            "malformed server error",
            Some(Frame::new(MSG_ERROR.raw(), b"peer-secret".to_vec())),
            "stage=read category=malformed_response",
        ),
        ("transport closed", None, "stage=read category=transport"),
    ];

    for (name, frame_opt, want) in cases {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let frame_clone = frame_opt.clone();
        let srv = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let _ = read_frame_async(&mut sock).await.expect("read auth");
            if let Some(f) = frame_clone {
                write_frame_async(&mut sock, &f).await.expect("write reply");
            }
        });

        let (_tx, rx) = watch::channel(false);
        let st = Arc::new(Stats::new());
        simulate_client(
            rx,
            Options {
                addr: addr.to_string(),
                unique_id: "account-secret".to_owned(),
                password: "credential-secret".to_owned(),
                ..Options::default()
            },
            Arc::clone(&st),
            3,
            None,
        )
        .await;
        srv.await.expect("server");
        assert_eq!(st.auth_fail.load(Ordering::Relaxed), 1, "{name}");
        assert_eq!(st.auth_ok.load(Ordering::Relaxed), 0, "{name}");
        let got = st.auth_failure(3).expect(name).to_string();
        assert_eq!(got, *want, "{name}");
    }
}

#[tokio::test]
async fn test_loadtest_requires_selected_authorization_model() {
    for selected in ["", "roles-v1"] {
        for received in ["", "roles-v1", "roles-v2"] {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let (cancel_tx, cancel_rx) = watch::channel(false);
            let received_owned = received.to_owned();
            let srv = tokio::spawn(async move {
                let (mut sock, _) = listener.accept().await.expect("accept");
                let f = read_frame_async(&mut sock).await.expect("read auth");
                let req: Authenticate = decode(Some(&f)).expect("decode auth");
                assert_eq!(
                    req.authorization_models,
                    vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()]
                );
                send_msg(
                    &mut sock,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        ok: true,
                        authorization_model: received_owned.clone(),
                        ..AuthResponse::default()
                    },
                )
                .await
                .expect("write auth resp");
                if received_owned != AUTHORIZATION_MODEL_ROLES_V1 {
                    let next =
                        tokio::time::timeout(Duration::from_secs(2), read_frame_async(&mut sock))
                            .await
                            .expect("client must close immediately without timeout");
                    assert!(next.is_err(), "sent protected traffic after model mismatch");
                } else {
                    let _ = cancel_tx.send(true);
                    let _ = write_frame_async(
                        &mut sock,
                        &Frame::new(MSG_SNAPSHOT.raw(), b"{}".to_vec()),
                    )
                    .await;
                }
            });

            let st = Arc::new(Stats::new());
            simulate_client(
                cancel_rx,
                Options {
                    addr: addr.to_string(),
                    unique_id: "fixture".to_owned(),
                    password: "pw".to_owned(),
                    authorization_model: selected.to_owned(),
                    channel: 0,
                    ..Options::default()
                },
                Arc::clone(&st),
                0,
                None,
            )
            .await;
            srv.await.expect("server");
            if received != AUTHORIZATION_MODEL_ROLES_V1 {
                assert_eq!(
                    st.auth_fail.load(Ordering::Relaxed),
                    1,
                    "selected={selected:?} received={received:?}"
                );
                assert_eq!(
                    st.auth_ok.load(Ordering::Relaxed),
                    0,
                    "selected={selected:?} received={received:?}"
                );
            } else {
                assert_eq!(
                    st.auth_ok.load(Ordering::Relaxed),
                    1,
                    "selected={selected:?} received={received:?}"
                );
                assert_eq!(
                    st.auth_fail.load(Ordering::Relaxed),
                    0,
                    "selected={selected:?} received={received:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn test_role_join_requires_exact_membership() {
    let (conn, peer) = tokio::io::duplex(8192);
    let (c_r, c_w) = tokio::io::split(conn);
    let (_p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);
    let chat = LoadChat::new().expect("chat");

    let srv = tokio::spawn(async move {
        let snapshot = TreeSnapshot {
            root_channels: vec![
                ChannelNode {
                    channel: Channel {
                        channel_id: 1,
                        ..Channel::default()
                    },
                    clients: vec![ClientInfo {
                        client_id: "other".to_owned(),
                        channel_id: 1,
                        ..ClientInfo::default()
                    }],
                    ..ChannelNode::default()
                },
                ChannelNode {
                    channel: Channel {
                        channel_id: 2,
                        ..Channel::default()
                    },
                    clients: vec![ClientInfo {
                        client_id: "self".to_owned(),
                        channel_id: 2,
                        ..ClientInfo::default()
                    }],
                    ..ChannelNode::default()
                },
            ],
            ..TreeSnapshot::default()
        };
        let payload = serde_json::to_vec(&snapshot).expect("json");
        write_frame_async(&mut p_w, &Frame::new(MSG_SNAPSHOT.raw(), payload))
            .await
            .expect("write snapshot");
        send_msg(
            &mut p_w,
            MSG_ERROR,
            &WireError {
                code: 4,
                message: "private diagnostic".to_owned(),
                ..WireError::default()
            },
        )
        .await
        .expect("write err");
    });

    let mut c_r = FrameReader::new(c_r);
    assert!(
        await_role_join_with_timeouts(
            &mut c_r,
            &writer,
            &chat,
            "self",
            1,
            Duration::from_secs(2),
            Duration::from_millis(200),
        )
        .await
        .is_err()
    );
    srv.await.expect("server");
}

#[tokio::test]
async fn test_await_role_join_accepts_acknowledged_home_lobby() {
    let (conn, peer) = tokio::io::duplex(4096);
    let (c_r, c_w) = tokio::io::split(conn);
    let mut c_r = FrameReader::new(c_r);
    let (_p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);
    let chat = LoadChat::new().expect("chat");

    let srv = tokio::spawn(async move {
        send_msg(
            &mut p_w,
            MSG_CHANNEL_JOINED,
            &ChannelJoined {
                client_id: "self".to_owned(),
                channel_id: 1,
            },
        )
        .await
        .expect("write joined");
        tokio::time::sleep(Duration::from_millis(300)).await;
    });

    await_role_join_with_timeouts(
        &mut c_r,
        &writer,
        &chat,
        "self",
        1,
        Duration::from_secs(2),
        Duration::from_millis(80),
    )
    .await
    .expect("acknowledged home join succeeds");
    srv.await.expect("server");
}

#[tokio::test]
async fn test_role_load_result_requires_every_client_confirmation() {
    let st = Stats::new();
    st.connects_ok.store(2, Ordering::Relaxed);
    st.auth_ok.store(2, Ordering::Relaxed);
    let opts = Options {
        clients: 2,
        authorization_model: "roles-v1".to_owned(),
        ..Options::default()
    };
    for confirmed in [0, 1] {
        st.chat_participants.store(confirmed, Ordering::Relaxed);
        assert!(st.result(&opts).is_err());
    }
    st.chat_participants.store(2, Ordering::Relaxed);
    st.result(&opts).expect("all confirmed");

    let bad = Options {
        authorization_model: "future".to_owned(),
        ..Options::default()
    };
    assert!(run(bad, Arc::new(Stats::new())).await.is_err());
}

#[test]
fn test_load_chat_requires_decryptable_correlated_echo() {
    let c = LoadChat::new().expect("chat");
    assert!(c.message().is_err());
    let key = sealed_key(&c, 1);
    c.install(&key).expect("install key 1");
    let message = c.message().expect("message");

    let make_event = |kind: &str, m: &ChatBroadcast| -> Frame {
        let mut data = Vec::new();
        m.wire_encode(&mut data).expect("encode");
        let payload = format!(
            "{{\"type\":{},\"data\":{}}}",
            serde_json::to_string(kind).unwrap(),
            String::from_utf8(data).unwrap()
        );
        Frame::new(MSG_EVENT.raw(), payload.into_bytes())
    };

    let base = ChatBroadcast {
        from_client_id: "self".to_owned(),
        text: message.text.clone(),
        key_id: message.key_id,
        enc: true,
        client_msg_id: message.client_msg_id.clone(),
        ..ChatBroadcast::default()
    };

    let cases: Vec<(&str, &str, ChatBroadcast, bool, bool, bool)> = vec![
        ("own echo", "chat", base.clone(), true, true, false),
        (
            "another sender",
            "chat",
            ChatBroadcast {
                from_client_id: "other".to_owned(),
                ..base.clone()
            },
            true,
            false,
            false,
        ),
        (
            "unrelated event",
            "user_joined",
            base.clone(),
            false,
            false,
            false,
        ),
        (
            "different request",
            "chat",
            ChatBroadcast {
                client_msg_id: "other".to_owned(),
                ..base.clone()
            },
            false,
            false,
            false,
        ),
        (
            "plaintext",
            "chat",
            ChatBroadcast {
                enc: false,
                ..base.clone()
            },
            false,
            false,
            true,
        ),
        (
            "corrupt ciphertext",
            "chat",
            ChatBroadcast {
                text: "invalid".to_owned(),
                ..base.clone()
            },
            false,
            false,
            true,
        ),
        (
            "unknown key",
            "chat",
            ChatBroadcast {
                key_id: 42,
                ..base.clone()
            },
            false,
            false,
            true,
        ),
        (
            "direct message",
            "chat",
            ChatBroadcast {
                direct: true,
                ..base.clone()
            },
            false,
            false,
            false,
        ),
    ];

    for (name, kind, m, want_recv, want_conf, want_err) in cases {
        let frame = make_event(kind, &m);
        let res = c.receive(&frame, "self");
        match res {
            Ok((r, conf)) => {
                assert!(!want_err, "{name}: expected err");
                assert_eq!((r, conf), (want_recv, want_conf), "{name}");
            }
            Err(_) => {
                assert!(want_err, "{name}: unexpected err");
            }
        }
    }

    for id in 2..20u32 {
        c.install(&sealed_key(&c, id)).expect("rotate");
    }
    // Re-installing old key 1 must be ignored.
    c.install(&key).expect("old key ignored");
    let next = c.message().expect("next message");
    assert_eq!(next.key_id, 19);
    assert_ne!(next.client_msg_id, message.client_msg_id);
    assert_eq!(c.cached_key_count(), 2);
}

#[tokio::test]
async fn test_load_setup_readers_retain_global_key_rotations() {
    for stage in ["snapshot", "media"] {
        let c = LoadChat::new().expect("chat");
        let key = sealed_key(&c, 7);
        let (conn, peer) = tokio::io::duplex(4096);
        let (mut c_r, c_w) = tokio::io::split(conn);
        let (_p_r, mut p_w) = tokio::io::split(peer);
        let writer = ControlWriter::new(c_w);

        let srv = tokio::spawn(async move {
            send_msg(&mut p_w, MSG_CHANNEL_KEY, &key)
                .await
                .expect("key");
            if stage == "snapshot" {
                write_frame_async(&mut p_w, &Frame::new(MSG_SNAPSHOT.raw(), b"{}".to_vec()))
                    .await
                    .expect("snap");
            } else {
                send_msg(
                    &mut p_w,
                    MSG_WEBRTC_ANSWER,
                    &WebRTCAnswer {
                        sdp: "answer".to_owned(),
                        ..WebRTCAnswer::default()
                    },
                )
                .await
                .expect("answer");
            }
        });

        if stage == "snapshot" {
            read_of_type(&mut c_r, MSG_SNAPSHOT, Duration::from_secs(1), |f| {
                c.observe(f)
            })
            .await
            .expect("snapshot");
        } else {
            read_webrtc_answer(&mut c_r, &writer, Duration::from_secs(1), |f| c.observe(f))
                .await
                .expect("answer");
        }
        srv.await.expect("server");
        let msg = c.message().expect("msg after key rotation");
        assert_eq!(msg.key_id, 7, "{stage}");
    }
}

#[tokio::test]
async fn test_initial_answer_rejects_multiple_pending_offers() {
    let (conn, peer) = tokio::io::duplex(4096);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let (_p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);

    let srv = tokio::spawn(async move {
        for _ in 0..2 {
            send_msg(
                &mut p_w,
                MSG_WEBRTC_OFFER,
                &WebRTCOffer {
                    sdp: "pending".to_owned(),
                    ..WebRTCOffer::default()
                },
            )
            .await
            .expect("offer");
        }
    });

    let start = Instant::now();
    let err = read_webrtc_answer(&mut c_r, &writer, Duration::from_secs(5), |_| Ok(()))
        .await
        .expect_err("multiple offers must fail");
    assert!(err.to_string().contains("multiple WebRTC offers"));
    assert!(start.elapsed() < Duration::from_secs(1));
    srv.await.expect("server");
}

#[tokio::test]
async fn test_answer_renegotiation_accepts_additional_publisher() {
    let srv_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let cli_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("client engine");
    let server = srv_engine.new_peer_connection("srv").expect("srv pc");
    let client = cli_engine.new_peer_connection("cli").expect("cli pc");

    let (reader_half, writer_half) = tokio::io::duplex(65536);
    let (mut r_read, _r_write) = tokio::io::split(reader_half);
    let (_w_read, w_write) = tokio::io::split(writer_half);
    let ctrl_writer = ControlWriter::new(w_write);

    for i in 0..2 {
        server
            .add_track(
                &format!("pub-stream-{i}"),
                &format!("pub-track-{i}"),
                false,
                RtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    ..RtpCodecCapability::default()
                },
                false,
            )
            .expect("add server track");
        let offer_sdp = server.create_offer().expect("create_offer");
        let frame = encode(
            MSG_WEBRTC_OFFER,
            &WebRTCOffer {
                sdp: offer_sdp,
                ..WebRTCOffer::default()
            },
        )
        .expect("encode");

        let w_clone = ctrl_writer.clone();
        let cli_clone = Arc::clone(&client);
        let ans_task =
            tokio::spawn(
                async move { answer_renegotiation(&w_clone, &cli_clone, None, &frame).await },
            );

        let answer_frame = read_frame_async(&mut r_read).await.expect("read answer");
        assert_eq!(answer_frame.msg_type, MSG_WEBRTC_ANSWER.raw());
        let answer: WebRTCAnswer = decode(Some(&answer_frame)).expect("decode answer");
        server
            .handle_answer(&answer.sdp)
            .expect("server handle_answer");
        ans_task.await.expect("join").expect("answer_renegotiation");
        assert_eq!(client.signaling_state(), SignalingState::Stable);
        assert_eq!(server.signaling_state(), SignalingState::Stable);
    }

    let final_sdp = client.local_description().expect("local sdp");
    assert_eq!(
        final_sdp.matches("\nm=audio ").count(),
        2,
        "renegotiation must accept both audio m-sections"
    );

    client.close();
    server.close();
    cli_engine.close();
    srv_engine.close();
}

#[tokio::test]
async fn test_opus_publisher_answers_offer_arriving_before_initial_answer() {
    let srv_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let remote = srv_engine.new_peer_connection("remote").expect("remote pc");

    let (conn, peer) = tokio::io::duplex(65536);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let (mut p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);

    let remote_srv = Arc::clone(&remote);
    let srv = tokio::spawn(async move {
        let frame = read_frame_async(&mut p_r)
            .await
            .expect("read initial offer");
        let initial: WebRTCOffer = decode(Some(&frame)).expect("decode offer");
        let answer_sdp = remote_srv.handle_offer(&initial.sdp).expect("handle_offer");

        // Add two remote publisher tracks so the server creates an additional
        // audio transceiver and sends a renegotiation offer before the initial
        // answer reaches the client.
        for j in 0..2 {
            remote_srv
                .add_track(
                    &format!("other-stream-{j}"),
                    &format!("other-mic-{j}"),
                    false,
                    RtpCodecCapability {
                        mime_type: MIME_TYPE_OPUS.to_owned(),
                        clock_rate: 48_000,
                        channels: 2,
                        ..RtpCodecCapability::default()
                    },
                    false,
                )
                .expect("add server track");
        }
        let early_offer_sdp = remote_srv.create_offer().expect("create early offer");

        send_msg(
            &mut p_w,
            MSG_WEBRTC_OFFER,
            &WebRTCOffer {
                sdp: early_offer_sdp,
                ..WebRTCOffer::default()
            },
        )
        .await
        .expect("send early offer");
        send_msg(
            &mut p_w,
            MSG_WEBRTC_ANSWER,
            &WebRTCAnswer {
                sdp: answer_sdp,
                ..WebRTCAnswer::default()
            },
        )
        .await
        .expect("send initial answer");

        let reply = tokio::time::timeout(Duration::from_secs(3), read_frame_async(&mut p_r))
            .await
            .expect("early offer answered in time")
            .expect("read early answer");
        assert_eq!(reply.msg_type, MSG_WEBRTC_ANSWER.raw());
        let response: WebRTCAnswer = decode(Some(&reply)).expect("decode early answer");
        remote_srv
            .handle_answer(&response.sdp)
            .expect("server handle_answer");
    });

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let st = Arc::new(Stats::new());
    let pub_handle = start_opus_publisher(
        &mut c_r,
        &writer,
        &[],
        false,
        true,
        cancel_rx,
        st,
        0,
        |_| Ok(()),
    )
    .await
    .expect("start_opus_publisher");

    srv.await.expect("server task");
    assert_eq!(remote.signaling_state(), SignalingState::Stable);
    let local_sdp = pub_handle.peer().local_description().expect("local sdp");
    assert_eq!(
        local_sdp.matches("\nm=audio ").count(),
        2,
        "early offer must add second audio section"
    );

    let _ = cancel_tx.send(true);
    pub_handle.close().await;
    remote.close();
    srv_engine.close();
}

/// Runs a lightweight loopback mock control server enforcing roles-v1 auth,
/// global key sealing, channel join snapshot, and encrypted chat fanout (or
/// rejection when `allow_send` is false) — ports `TestLoadtestSmoke` and
/// `TestRoleLoadtestUsesEncryptedAuthorizedChat`.
async fn run_mock_role_server(
    allow_send: bool,
) -> (String, watch::Sender<bool>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let global_key = random_bytes::<32>().expect("global key");
    let (stop_tx, mut stop_rx) = watch::channel(false);
    let (chat_tx, _) = broadcast::channel::<Frame>(64);
    let next_id = Arc::new(Mutex::new(1u64));

    let task = tokio::spawn(async move {
        let mut conns = Vec::new();
        loop {
            tokio::select! {
                _ = stop_rx.changed() => break,
                accepted = listener.accept() => {
                    let Ok((sock, _)) = accepted else { break; };
                    let chat_tx = chat_tx.clone();
                    let mut chat_rx = chat_tx.subscribe();
                    let next_id = Arc::clone(&next_id);
                    let mut c_stop = stop_rx.clone();
                    conns.push(tokio::spawn(async move {
                        let (mut r, mut w) = tokio::io::split(sock);
                        let Ok(frame) = read_frame_async(&mut r).await else { return; };
                        if frame.msg_type != MSG_AUTHENTICATE.raw() { return; }
                        let Ok(auth): Result<Authenticate, _> = decode(Some(&frame)) else { return; };
                        let ok = if auth.anonymous {
                            true
                        } else {
                            auth.username == "lt-uid" && auth.password == "pw"
                        };
                        if !ok {
                            let _ = send_msg(&mut w, MSG_AUTH_RESPONSE, &AuthResponse {
                                ok: false,
                                reason: "bad credentials".to_owned(),
                                ..AuthResponse::default()
                            }).await;
                            return;
                        }
                        let pub_bytes = STANDARD.decode(&auth.x25519_public_key).unwrap_or_default();
                        let Ok(pub_arr): Result<[u8; 32], _> = pub_bytes.try_into() else { return; };
                        let sealed = box_seal_anonymous(&global_key, &pub_arr).expect("seal");
                        let cid = {
                            let mut id = next_id.lock().await;
                            let v = *id;
                            *id += 1;
                            format!("client-{v}")
                        };
                        let resp = AuthResponse {
                            ok: true,
                            client_id: cid.clone(),
                            unique_id: if auth.anonymous { format!("guest:{cid}") } else { auth.username },
                            nickname: if auth.anonymous { auth.nickname } else { "loadtest".to_owned() },
                            authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
                            chat_keys: vec![ChannelKey {
                                channel_id: 0,
                                key_id: 1,
                                sealed_key: STANDARD.encode(sealed),
                            }],
                            ..AuthResponse::default()
                        };
                        if send_msg(&mut w, MSG_AUTH_RESPONSE, &resp).await.is_err() { return; }
                        let snap = serde_json::to_vec(&TreeSnapshot::default()).unwrap();
                        if write_frame_async(&mut w, &Frame::new(MSG_SNAPSHOT.raw(), snap)).await.is_err() { return; }

                        let w = Arc::new(Mutex::new(w));
                        let w_ev = Arc::clone(&w);
                        let mut ev_stop = c_stop.clone();
                        let ev_task = tokio::spawn(async move {
                            loop {
                                tokio::select! {
                                    _ = ev_stop.changed() => break,
                                    ev = chat_rx.recv() => {
                                        if let Ok(ev_frame) = ev {
                                            let mut guard = w_ev.lock().await;
                                            if write_frame_async(&mut *guard, &ev_frame).await.is_err() {
                                                break;
                                            }
                                        }
                                    }
                                }
                            }
                        });

                        let mut joined_channels: HashMap<i64, bool> = HashMap::new();
                        loop {
                            let frame = tokio::select! {
                                _ = c_stop.changed() => break,
                                res = read_frame_async(&mut r) => match res {
                                    Ok(f) => f,
                                    Err(_) => break,
                                }
                            };
                            match MessageType(frame.msg_type) {
                                MSG_JOIN_CHANNEL => {
                                    if let Ok(req) = decode::<JoinChannel>(Some(&frame)) {
                                        joined_channels.insert(req.channel_id, true);
                                        let mut guard = w.lock().await;
                                        let _ = send_msg(&mut *guard, MSG_CHANNEL_JOINED, &ChannelJoined {
                                            client_id: cid.clone(),
                                            channel_id: req.channel_id,
                                        }).await;
                                        let snap = TreeSnapshot {
                                            root_channels: vec![ChannelNode {
                                                channel: Channel {
                                                    channel_id: req.channel_id,
                                                    name: "Load".to_owned(),
                                                    ..Channel::default()
                                                },
                                                clients: vec![ClientInfo {
                                                    client_id: cid.clone(),
                                                    channel_id: req.channel_id,
                                                    ..ClientInfo::default()
                                                }],
                                                ..ChannelNode::default()
                                            }],
                                            ..TreeSnapshot::default()
                                        };
                                        let payload = serde_json::to_vec(&snap).unwrap();
                                        let _ = write_frame_async(&mut *guard, &Frame::new(MSG_SNAPSHOT.raw(), payload)).await;
                                    }
                                }
                                MSG_CHAT_SEND => {
                                    if !allow_send {
                                        let mut guard = w.lock().await;
                                        let _ = send_msg(&mut *guard, MSG_ERROR, &WireError {
                                            code: 4,
                                            message: "permission denied".to_owned(),
                                            origin_type: MSG_CHAT_SEND.raw(),
                                            ..WireError::default()
                                        }).await;
                                        continue;
                                    }
                                    if let Ok(chat) = decode::<ChatSend>(Some(&frame)) {
                                        let bc = ChatBroadcast {
                                            from_client_id: cid.clone(),
                                            text: chat.text,
                                            enc: chat.enc,
                                            key_id: chat.key_id,
                                            client_msg_id: chat.client_msg_id,
                                            ..ChatBroadcast::default()
                                        };
                                        let mut data = Vec::new();
                                        bc.wire_encode(&mut data).unwrap();
                                        let ev_payload = format!(
                                            "{{\"type\":\"chat\",\"data\":{}}}",
                                            String::from_utf8(data).unwrap()
                                        );
                                        let _ = chat_tx.send(Frame::new(MSG_EVENT.raw(), ev_payload.into_bytes()));
                                    }
                                }
                                _ => {}
                            }
                        }
                        ev_task.abort();
                    }));
                }
            }
        }
        for c in conns {
            c.abort();
        }
    });

    (addr, stop_tx, task)
}

#[tokio::test]
async fn test_loadtest_smoke() {
    let (addr, stop_tx, task) = run_mock_role_server(true).await;
    let st = Arc::new(Stats::new());
    let opts = Options {
        addr,
        clients: 3,
        duration: GoDuration::from_nanos(800_000_000),
        ramp: GoDuration::from_nanos(100_000_000),
        unique_id: "lt-uid".to_owned(),
        password: "pw".to_owned(),
        channel: 1,
        ..Options::default()
    };
    run(opts, Arc::clone(&st)).await.expect("smoke run");
    assert_eq!(st.connects_ok.load(Ordering::Relaxed), 3);
    assert_eq!(st.auth_ok.load(Ordering::Relaxed), 3);
    assert_eq!(
        st.connects_fail.load(Ordering::Relaxed) + st.auth_fail.load(Ordering::Relaxed),
        0
    );
    assert!(st.chat_sent.load(Ordering::Relaxed) > 0);
    assert_eq!(st.chat_participants.load(Ordering::Relaxed), 3);
    let _ = stop_tx.send(true);
    let _ = task.await;
}

#[tokio::test]
async fn test_role_loadtest_uses_encrypted_authorized_chat() {
    for allowed in [true, false] {
        for guest in [false, true] {
            let (addr, stop_tx, task) = run_mock_role_server(allowed).await;
            let st = Arc::new(Stats::new());
            let opts = Options {
                addr,
                clients: 2,
                duration: GoDuration::from_nanos(700_000_000),
                ramp: GoDuration::from_secs(0),
                unique_id: "lt-uid".to_owned(),
                password: "pw".to_owned(),
                anonymous: guest,
                authorization_model: "roles-v1".to_owned(),
                channel: 1,
                ..Options::default()
            };
            let res = run(opts, Arc::clone(&st)).await;
            let _ = stop_tx.send(true);
            let _ = task.await;
            if allowed {
                assert!(
                    res.is_ok()
                        && st.chat_participants.load(Ordering::Relaxed) == 2
                        && st.chat_recv.load(Ordering::Relaxed) >= 2,
                    "allowed={allowed} guest={guest}: res={res:?}"
                );
            } else {
                assert!(
                    res.is_err()
                        && st.auth_ok.load(Ordering::Relaxed) == 2
                        && st.session_fail.load(Ordering::Relaxed) == 2
                        && st.chat_participants.load(Ordering::Relaxed) == 0,
                    "allowed={allowed} guest={guest}: res={res:?}"
                );
            }
        }
    }
}

#[test]
fn test_server_name_for_host_rejects_invalid_names() {
    assert!(server_name_for_host("bad_host").is_err());
    assert!(server_name_for_host("[fe80::1%eth0]").is_err());
    assert!(server_name_for_host("").is_err());
    assert!(server_name_for_host("localhost").is_ok());
    assert!(server_name_for_host("127.0.0.1").is_ok());
    assert!(server_name_for_host("::1").is_ok());

    let bad_tls = Options {
        addr: "bad_host:12333".to_owned(),
        tls_verify: true,
        ..Options::default()
    };
    assert!(control_tls_config(&bad_tls).is_err());
}

#[tokio::test]
async fn test_control_writer_write_timeout_and_stalled_server_shutdown() {
    // Part 1: ControlWriter bounds stalled writes instead of hanging forever.
    let (_reader, writer) = tokio::io::duplex(16);
    let cw = ControlWriter::new(writer).with_write_timeout(Duration::from_millis(80));
    let big = Frame::new(MSG_CHAT_SEND.raw(), vec![b'x'; 256]);
    let start = Instant::now();
    let err = cw
        .write_frame(&big)
        .await
        .expect_err("stalled write must time out");
    assert!(err.is_timeout(), "got {err}");
    assert!(start.elapsed() < Duration::from_secs(1));

    // Part 2: Zero-read stalled server after auth/join must not deadlock shutdown.
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();
    let srv = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.expect("accept");
        let (mut r, mut w) = tokio::io::split(sock);
        let auth_f = read_frame_async(&mut r).await.expect("auth");
        let auth: Authenticate = decode(Some(&auth_f)).expect("decode auth");
        let pub_raw = STANDARD.decode(&auth.x25519_public_key).expect("b64");
        let pub_arr: [u8; 32] = pub_raw.try_into().expect("32 bytes");
        let scope_key = [42u8; 32];
        let sealed = box_seal_anonymous(&scope_key, &pub_arr).expect("seal");
        let _ = send_msg(
            &mut w,
            MSG_AUTH_RESPONSE,
            &AuthResponse {
                ok: true,
                client_id: "c-stall".to_owned(),
                unique_id: "guest:c-stall".to_owned(),
                nickname: "loadtest-0".to_owned(),
                authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
                chat_keys: vec![ChannelKey {
                    channel_id: 0,
                    key_id: 1,
                    sealed_key: STANDARD.encode(sealed),
                }],
                ..AuthResponse::default()
            },
        )
        .await;
        let snap = serde_json::to_vec(&TreeSnapshot::default()).unwrap();
        let _ = write_frame_async(&mut w, &Frame::new(MSG_SNAPSHOT.raw(), snap)).await;
        let _join = read_frame_async(&mut r).await.expect("join");
        let _ = send_msg(
            &mut w,
            MSG_CHANNEL_JOINED,
            &ChannelJoined {
                client_id: "c-stall".to_owned(),
                channel_id: 1,
            },
        )
        .await;
        let snap = TreeSnapshot {
            root_channels: vec![ChannelNode {
                channel: Channel {
                    channel_id: 1,
                    ..Channel::default()
                },
                clients: vec![ClientInfo {
                    client_id: "c-stall".to_owned(),
                    channel_id: 1,
                    ..ClientInfo::default()
                }],
                ..ChannelNode::default()
            }],
            ..TreeSnapshot::default()
        };
        let _ = write_frame_async(
            &mut w,
            &Frame::new(MSG_SNAPSHOT.raw(), serde_json::to_vec(&snap).unwrap()),
        )
        .await;
        // Stop reading completely and send pings to exercise reader->writer contention.
        for _ in 0..5 {
            let _ = send_msg(&mut w, noxa_netproto::MSG_PING, &noxa_netproto::Ping).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    });

    let st = Arc::new(Stats::new());
    let opts = Options {
        addr,
        clients: 1,
        duration: GoDuration::from_nanos(200_000_000),
        ramp: GoDuration::from_secs(0),
        anonymous: true,
        channel: 1,
        ..Options::default()
    };
    let start = Instant::now();
    let _ = run(opts, st).await;
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "shutdown against stalled server took {:?}",
        start.elapsed()
    );
    srv.abort();
}

/// Publishes through a TURN server reached over `transport` and returns once
/// the far end received media.
async fn publish_through_turn(transport: &str) {
    let srv_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let remote = srv_engine.new_peer_connection("remote").expect("remote pc");
    let (track_tx, track_rx) = std::sync::mpsc::channel();
    remote.set_on_track(Arc::new(move |t| {
        let _ = track_tx.send(t);
    }));

    let manager = noxa_turn::Manager::new("test", 8, 1 << 20);
    let turn = noxa_turn::listen(
        noxa_config::TurnConfig {
            managed: true,
            listen_addr: "127.0.0.1:0".to_owned(),
            public_ip: "127.0.0.1".to_owned(),
            relay_min_port: 30000,
            relay_max_port: 39999,
            allowed_peers: vec![remote.local_udp_addr().to_string()],
            max_allocations: 8,
            bytes_per_second: 1 << 20,
            realm: "test".to_owned(),
            ..noxa_config::TurnConfig::default()
        },
        Arc::clone(&manager),
        None,
    )
    .await
    .expect("turn server");
    manager.register("s", "acct");
    manager.authorize("s", true);
    let lease = manager.issue("s").expect("lease");
    let address = if transport == "udp" {
        turn.udp_addr()
    } else {
        turn.tcp_addr()
    };
    let servers = [IceServer {
        urls: vec![
            "stun:127.0.0.1:1".to_owned(),
            format!("turn:{address}?transport={transport}"),
        ],
        username: lease.username.clone(),
        credential: lease.password.clone(),
    }];

    let (conn, peer) = tokio::io::duplex(65536);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let (mut p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);
    let remote_srv = Arc::clone(&remote);
    let srv = tokio::spawn(async move {
        let frame = read_frame_async(&mut p_r).await.expect("read offer");
        let offer: WebRTCOffer = decode(Some(&frame)).expect("decode offer");
        let candidates: Vec<&str> = offer
            .sdp
            .lines()
            .filter(|line| line.starts_with("a=candidate:"))
            .collect();
        assert!(!candidates.is_empty());
        assert!(
            candidates.iter().all(|line| line.contains("typ relay")),
            "only the relayed address may be offered: {candidates:?}"
        );
        let sdp = remote_srv.handle_offer(&offer.sdp).expect("handle_offer");
        send_msg(
            &mut p_w,
            MSG_WEBRTC_ANSWER,
            &WebRTCAnswer {
                sdp,
                ..WebRTCAnswer::default()
            },
        )
        .await
        .expect("send answer");
    });

    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let st = Arc::new(Stats::new());
    let publisher = start_opus_publisher(
        &mut c_r,
        &writer,
        &servers,
        true,
        true,
        cancel_rx,
        Arc::clone(&st),
        0,
        |_| Ok(()),
    )
    .await
    .expect("start_opus_publisher");
    srv.await.expect("server task");

    let packet = tokio::task::spawn_blocking(move || {
        track_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("remote track")
            .read_rtp_timeout(Duration::from_secs(5))
            .expect("read_rtp_timeout")
            .expect("Opus RTP packet")
    })
    .await
    .expect("reader");
    assert_eq!(packet.payload, vec![0xF8, 0xFF, 0xFE]);
    assert_eq!(st.webrtc_ok.load(Ordering::Relaxed), 1);

    publisher.close().await;
    remote.close();
    srv_engine.close();
}

#[tokio::test(flavor = "multi_thread")]
async fn test_relay_only_media_flows_through_turn() {
    publish_through_turn("udp").await;
    publish_through_turn("tcp").await;
}

#[tokio::test]
async fn test_relay_only_without_a_turn_server_fails() {
    let opts = Options {
        anonymous: true,
        webrtc: true,
        relay_only: true,
        clients: 1,
        ..Options::default()
    };
    validate_cli_options(&opts).expect("-ice-relay-only is supported");

    let (conn, _peer) = tokio::io::duplex(1024);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let writer = ControlWriter::new(c_w);
    let (_tx, rx) = watch::channel(false);
    let result = start_opus_publisher(
        &mut c_r,
        &writer,
        &[],
        true,
        true,
        rx,
        Arc::new(Stats::new()),
        0,
        |_| Ok(()),
    )
    .await;
    let Err(err) = result else {
        panic!("a relay-only publisher needs a TURN server");
    };
    assert!(err.to_string().contains("TURN relay"), "got {err}");
}

#[tokio::test]
async fn test_relay_allocation_stops_on_cancel() {
    // Accepts the connection and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let servers = [IceServer {
        urls: vec![format!(
            "turn:{}?transport=tcp",
            silent.local_addr().unwrap()
        )],
        username: "u".to_owned(),
        credential: "p".to_owned(),
    }];
    let (conn, _peer) = tokio::io::duplex(1024);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let writer = ControlWriter::new(c_w);
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let stats = Arc::new(Stats::new());
    let publisher = start_opus_publisher(
        &mut c_r,
        &writer,
        &servers,
        true,
        true,
        cancel_rx,
        stats,
        0,
        |_| Ok(()),
    );
    let cancel = async {
        let _held = silent.accept().await.unwrap();
        cancel_tx.send(true).unwrap();
        std::future::pending::<()>().await;
    };
    let result = tokio::select! {
        result = publisher => result,
        () = cancel => unreachable!(),
    };
    let Err(err) = result else {
        panic!("a cancelled allocation must fail");
    };
    assert!(err.to_string().contains("cancelled"), "got {err}");
}

#[tokio::test]
async fn test_await_role_join_cancel_safe_no_frame_desync() {
    use tokio::io::AsyncWriteExt as _;

    let (conn, peer) = tokio::io::duplex(4096);
    let (c_r, c_w) = tokio::io::split(conn);
    let mut reader = FrameReader::new(c_r);
    let (_p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);
    let chat = LoadChat::new().expect("chat");

    let pong_frame = encode(noxa_netproto::MSG_PONG, &noxa_netproto::Pong).expect("encode pong");
    let mut pong_wire = Vec::new();
    let total = (2 + pong_frame.payload.len()) as u32;
    pong_wire.extend_from_slice(&total.to_be_bytes());
    pong_wire.extend_from_slice(&pong_frame.msg_type.to_be_bytes());
    pong_wire.extend_from_slice(&pong_frame.payload);

    let srv = tokio::spawn(async move {
        send_msg(
            &mut p_w,
            MSG_CHANNEL_JOINED,
            &ChannelJoined {
                client_id: "self".to_owned(),
                channel_id: 1,
            },
        )
        .await
        .expect("write joined");
        // Write ONLY the first 2 bytes of the next frame before ack_timeout fires.
        p_w.write_all(&pong_wire[..2]).await.expect("partial write");
        p_w.flush().await.expect("flush");
        tokio::time::sleep(Duration::from_millis(120)).await;
        // Finish the frame after await_role_join_with_timeouts has returned.
        p_w.write_all(&pong_wire[2..]).await.expect("rest write");
        p_w.flush().await.expect("flush");
    });

    await_role_join_with_timeouts(
        &mut reader,
        &writer,
        &chat,
        "self",
        1,
        Duration::from_secs(2),
        Duration::from_millis(50),
    )
    .await
    .expect("acknowledged home join succeeds despite mid-frame timeout");

    let next = reader
        .read_frame()
        .await
        .expect("subsequent frame remains synchronized");
    assert_eq!(MessageType(next.msg_type), noxa_netproto::MSG_PONG);
    srv.await.expect("server");
}

#[test]
fn test_nacl_rejects_low_order_public_keys() {
    let (pub_k, priv_k) = generate_keypair().expect("keypair");
    let zero_key = [0u8; 32];
    let mut low_order_one = [0u8; 32];
    low_order_one[0] = 1;
    let nonce = [7u8; 24];

    assert!(box_precompute(&zero_key, &priv_k).is_none());
    assert!(box_precompute(&low_order_one, &priv_k).is_none());
    assert!(box_seal(b"msg", &nonce, &zero_key, &priv_k).is_err());
    assert!(box_seal_anonymous(b"msg", &zero_key).is_err());
    assert!(box_open(&[0u8; 32], &nonce, &zero_key, &priv_k).is_none());

    let mut fake_anon = vec![0u8; 64];
    fake_anon[..32].copy_from_slice(&zero_key);
    assert!(box_open_anonymous(&fake_anon, &pub_k, &priv_k).is_none());
}

#[tokio::test]
async fn test_read_webrtc_answer_caps_remote_ice_candidates() {
    let (conn, peer) = tokio::io::duplex(64 * 1024);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let (_p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);

    let srv = tokio::spawn(async move {
        let cand = noxa_netproto::IceCandidate {
            candidate: "candidate:1 1 UDP 1 127.0.0.1 9 typ host".to_owned(),
            sdp_mid: "0".to_owned(),
            sdp_mline_index: 0,
            ..noxa_netproto::IceCandidate::default()
        };
        for _ in 0..=noxa_webrtc::MAX_REMOTE_ICE_CANDIDATES {
            if send_msg(&mut p_w, noxa_netproto::MSG_ICE_CANDIDATE, &cand)
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let err = read_webrtc_answer(&mut c_r, &writer, Duration::from_secs(5), |_| Ok(()))
        .await
        .expect_err("excessive ICE candidates must be rejected");
    assert!(err.to_string().contains("too many remote ICE candidates"));
    let _ = srv.await;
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
        ("010", 8),
        ("0o75", 61),
        ("0b1010_0001", 0b1010_0001),
        ("1_000", 1000),
        ("0x_100", 256),
        ("0x_1f", 0x1f),
        ("-010", -8),
        ("-9223372036854775808", i64::MIN),
        ("9223372036854775807", i64::MAX),
    ] {
        let args = vec!["-channel".to_owned(), raw.to_owned()];
        match parse_args(&args).expect(raw) {
            ParsedArgs::Run(o) => assert_eq!(o.channel, want, "raw={raw}"),
            ParsedArgs::Help => panic!("unexpected help"),
        }
    }
    for bad in [
        "_10", "10_", "1__0", "0x", "0x_", "++1", "+-1", "-+1", "--1", "0x+1", "0x-1", "0b+1",
        "0o+1",
    ] {
        let args = vec!["-channel".to_owned(), bad.to_owned()];
        let err = parse_args(&args).expect_err(&format!("expected syntax error for {bad}"));
        assert!(err.ends_with(": parse error"), "raw={bad} err={err}");
    }
    for overflow in [
        "9223372036854775808",
        "-9223372036854775809",
        "99999999999999999999999999",
    ] {
        let args = vec!["-channel".to_owned(), overflow.to_owned()];
        let err = parse_args(&args).expect_err(&format!("expected range error for {overflow}"));
        assert!(
            err.ends_with(": value out of range"),
            "raw={overflow} err={err}"
        );
    }
}

#[test]
fn test_control_tls_config_rejects_whitespace_fingerprint() {
    let ws = Options {
        addr: "127.0.0.1:12333".to_owned(),
        tls_pin: "   ".to_owned(),
        ..Options::default()
    };
    let err = match control_tls_config(&ws) {
        Ok(_) => panic!("whitespace fingerprint must not fall back to plaintext"),
        Err(e) => e,
    };
    assert!(err.contains("32 SHA-256 bytes"), "err={err}");

    let conflict = Options {
        addr: "127.0.0.1:12333".to_owned(),
        tls_verify: true,
        tls_pin: " ".to_owned(),
        ..Options::default()
    };
    let err2 = match control_tls_config(&conflict) {
        Ok(_) => panic!("whitespace fingerprint + -tls must fail as conflicting modes"),
        Err(e) => e,
    };
    assert!(err2.contains("choose only one"), "err2={err2}");

    let padded = Options {
        addr: "127.0.0.1:12333".to_owned(),
        tls_pin: format!("  {}  ", "ab".repeat(32)),
        ..Options::default()
    };
    assert!(
        control_tls_config(&padded)
            .expect("padded valid fingerprint accepted")
            .is_some()
    );
}

#[tokio::test]
async fn test_control_writer_poisons_all_clones_after_interrupted_write() {
    use tokio::io::AsyncReadExt as _;

    let (mut reader, writer) = tokio::io::duplex(16);
    let cw1 = ControlWriter::new(writer).with_write_timeout(Duration::from_millis(50));
    let cw2 = cw1.clone();

    let big = Frame::new(MSG_CHAT_SEND.raw(), vec![b'x'; 256]);
    let err = cw1
        .write_frame(&big)
        .await
        .expect_err("stalled frame must time out");
    assert!(err.is_timeout(), "got {err}");

    // Drain any partial bytes so the pipe has room again.
    let mut drained = [0u8; 64];
    let _ = tokio::time::timeout(Duration::from_millis(50), reader.read(&mut drained)).await;

    // Subsequent writes through any clone must be rejected immediately without
    // writing bytes onto the desynchronized stream.
    let small = Frame::new(noxa_netproto::MSG_PONG.raw(), Vec::new());
    let err2 = cw2
        .write_frame(&small)
        .await
        .expect_err("poisoned writer clone must reject subsequent writes");
    assert!(
        matches!(err2, ProtocolError::Io(ref e) if e.kind() == std::io::ErrorKind::BrokenPipe),
        "got {err2}"
    );
    let extra = tokio::time::timeout(Duration::from_millis(50), reader.read(&mut drained)).await;
    assert!(
        extra.is_err(),
        "poisoned writer must not emit any bytes: {extra:?}"
    );
}

#[tokio::test]
async fn test_read_webrtc_answer_propagates_pong_write_failure() {
    // Separate read and write pipes so dropping `dead_r` breaks PONG writes
    // immediately while `c_r` remains open for the server's PING.
    let (mut c_r, mut p_w) = tokio::io::duplex(4096);
    let (dead_r, c_w) = tokio::io::duplex(64);
    drop(dead_r);
    let writer = ControlWriter::new(c_w);

    let srv = tokio::spawn(async move {
        let _ = send_msg(&mut p_w, noxa_netproto::MSG_PING, &noxa_netproto::Ping).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
    });

    let start = Instant::now();
    let err = read_webrtc_answer(&mut c_r, &writer, Duration::from_secs(5), |_| Ok(()))
        .await
        .expect_err("PONG write failure must propagate");
    assert!(
        matches!(err, ProtocolError::Io(ref e) if e.kind() == std::io::ErrorKind::BrokenPipe),
        "expected BrokenPipe from PONG write, got {err}"
    );
    assert!(start.elapsed() < Duration::from_secs(1), "err={err}");
    srv.abort();
}

#[test]
fn test_cli_main_tls_fingerprint_logging_does_not_deadlock_stdout() {
    let dir = std::env::temp_dir().join(format!("noxa-lt-cli-tls-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let (cert, _fingerprint) =
        noxa_tlscert::ensure(&dir, None, None, &["localhost"]).expect("cert");
    let server_cfg = ServerConfig::builder_with_provider(Arc::new(noxa_tlscert::provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .with_no_client_auth()
        .with_single_cert(cert.chain.clone(), cert.key.clone_key())
        .expect("server cert");

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    let srv_thread = std::thread::spawn(move || {
        rt.block_on(async move {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            addr_tx.send(addr).expect("send addr");
            let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
            if let Ok((sock, _)) = listener.accept().await
                && let Ok(mut tls) = acceptor.accept(sock).await
            {
                let _ = read_frame_async(&mut tls).await;
                let _ = send_msg(
                    &mut tls,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        ok: false,
                        reason: "done".to_owned(),
                        ..AuthResponse::default()
                    },
                )
                .await;
            }
        });
    });
    let addr = addr_rx.recv().expect("recv addr");

    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let cli_thread = std::thread::spawn(move || {
        let args = vec![
            "-addr".to_owned(),
            addr.to_string(),
            "-anonymous".to_owned(),
            "-tls-insecure".to_owned(),
            "-clients".to_owned(),
            "1".to_owned(),
            "-duration".to_owned(),
            "200ms".to_owned(),
            "-ramp".to_owned(),
            "0s".to_owned(),
        ];
        let mut stdout = std::io::stdout();
        let mut stderr = std::io::stderr();
        let code = noxa_cmd_loadtest::cli_main("noxa-loadtest", &args, &mut stdout, &mut stderr);
        let _ = done_tx.send(code);
    });

    let code = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("cli_main must not deadlock when TLS logs server fingerprint to stdout");
    assert_eq!(code, 1);
    cli_thread.join().expect("cli join");
    srv_thread.join().expect("srv join");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn test_opus_publisher_waits_for_delayed_connection_and_publishes_rtp() {
    fn strip_candidates(sdp: &str) -> (String, Vec<String>) {
        let mut kept = String::with_capacity(sdp.len());
        let mut cands = Vec::new();
        for line in sdp.split_inclusive('\n') {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if let Some(cand) = trimmed.strip_prefix("a=")
                && cand.starts_with("candidate:")
            {
                cands.push(cand.to_owned());
                continue;
            }
            kept.push_str(line);
        }
        (kept, cands)
    }

    let srv_engine = Engine::new_with_network(
        &[],
        false,
        NetworkConfig {
            udp_addr: "127.0.0.1:0".to_owned(),
            ..NetworkConfig::default()
        },
    )
    .expect("server engine");
    let remote = srv_engine.new_peer_connection("remote").expect("remote pc");
    let (track_tx, track_rx) = std::sync::mpsc::channel();
    remote.set_on_track(Arc::new(move |t| {
        let _ = track_tx.send(t);
    }));

    let (conn, peer) = tokio::io::duplex(65536);
    let (mut c_r, c_w) = tokio::io::split(conn);
    let (mut p_r, mut p_w) = tokio::io::split(peer);
    let writer = ControlWriter::new(c_w);

    let remote_srv = Arc::clone(&remote);
    let srv = tokio::spawn(async move {
        let frame = read_frame_async(&mut p_r)
            .await
            .expect("read initial offer");
        let initial: WebRTCOffer = decode(Some(&frame)).expect("decode offer");
        let (offer_no_ice, offer_cands) = strip_candidates(&initial.sdp);
        let answer_sdp = remote_srv
            .handle_offer(&offer_no_ice)
            .expect("handle_offer");
        let (answer_no_ice, answer_cands) = strip_candidates(&answer_sdp);
        send_msg(
            &mut p_w,
            MSG_WEBRTC_ANSWER,
            &WebRTCAnswer {
                sdp: answer_no_ice,
                ..WebRTCAnswer::default()
            },
        )
        .await
        .expect("send answer");
        (offer_cands, answer_cands)
    });

    let (cancel_tx, cancel_rx) = watch::channel(false);
    let st = Arc::new(Stats::new());
    let pub_handle = start_opus_publisher(
        &mut c_r,
        &writer,
        &[],
        false,
        true,
        cancel_rx,
        Arc::clone(&st),
        0,
        |_| Ok(()),
    )
    .await
    .expect("start_opus_publisher");
    let (offer_cands, answer_cands) = srv.await.expect("server task");
    assert!(!offer_cands.is_empty() && !answer_cands.is_empty());

    // Delay ICE/DTLS establishment beyond multiple 20ms pacing intervals while
    // the publisher is already running. Neither pre-connection errors nor
    // premature rtp_sent counts may occur.
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert_eq!(st.webrtc_ok.load(Ordering::Relaxed), 0);
    assert_eq!(st.webrtc_fail.load(Ordering::Relaxed), 0);
    assert_eq!(st.rtp_sent.load(Ordering::Relaxed), 0);
    assert_eq!(st.rtp_send_participants.load(Ordering::Relaxed), 0);

    for cand in &offer_cands {
        remote
            .add_ice_candidate(cand, Some("0"), Some(0))
            .expect("add offer cand");
    }
    for cand in &answer_cands {
        pub_handle
            .peer()
            .add_ice_candidate(cand, Some("0"), Some(0))
            .expect("add answer cand");
    }

    // Wait for ICE/DTLS to connect and RTP packets to be published and received.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline
        && (st.webrtc_ok.load(Ordering::Relaxed) == 0
            || st.rtp_send_participants.load(Ordering::Relaxed) == 0)
    {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(st.webrtc_ok.load(Ordering::Relaxed), 1);
    assert_eq!(st.webrtc_fail.load(Ordering::Relaxed), 0);
    assert!(st.rtp_sent.load(Ordering::Relaxed) >= 1);
    assert_eq!(st.rtp_send_participants.load(Ordering::Relaxed), 1);

    let remote_track = track_rx
        .recv_timeout(Duration::from_secs(3))
        .expect("remote peer must receive published Opus track");
    let pkt = remote_track
        .read_rtp_timeout(Duration::from_secs(3))
        .expect("read_rtp_timeout")
        .expect("remote peer must receive Opus RTP packet");
    assert_eq!(pkt.payload, vec![0xF8, 0xFF, 0xFE]);

    let _ = cancel_tx.send(true);
    pub_handle.close().await;
    remote.close();
    srv_engine.close();
}

#[tokio::test]
async fn test_await_role_join_caps_repeated_acks_and_honors_cancel() {
    use noxa_cmd_loadtest::role_protocol::await_role_join_with_timeouts_and_cancel;

    // Repeated MSG_CHANNEL_JOINED frames every 20ms must NOT extend a 60ms ack deadline.
    let (mut server, client) = tokio::io::duplex(4096);
    let (reader_half, writer_half) = tokio::io::split(client);
    let mut reader = FrameReader::new(reader_half);
    let writer = ControlWriter::new(writer_half);
    let chat = LoadChat::new().expect("chat");
    let (_cancel_tx, mut cancel_rx) = watch::channel(false);

    let spam = tokio::spawn(async move {
        for _ in 0..10 {
            let f = Frame::new(MSG_CHANNEL_JOINED.0, b"{}".to_vec());
            if noxa_cmd_loadtest::write_frame_async(&mut server, &f)
                .await
                .is_err()
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });

    let start = Instant::now();
    let res = await_role_join_with_timeouts_and_cancel(
        &mut reader,
        &writer,
        &chat,
        "c1",
        3,
        Duration::from_secs(2),
        Duration::from_millis(60),
        Some(&mut cancel_rx),
    )
    .await;
    spam.abort();
    assert!(
        res.is_ok(),
        "acknowledged home-lobby join must return Ok: {res:?}"
    );
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "repeated MSG_CHANNEL_JOINED extended ack wait to {:?}",
        start.elapsed()
    );

    // Cancellation exits immediately even before initial_timeout expires.
    let (_server2, client2) = tokio::io::duplex(1024);
    let (r2, w2) = tokio::io::split(client2);
    let mut reader2 = FrameReader::new(r2);
    let writer2 = ControlWriter::new(w2);
    let (cancel_tx2, mut cancel_rx2) = watch::channel(false);
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = cancel_tx2.send(true);
    });
    let start2 = Instant::now();
    let res2 = await_role_join_with_timeouts_and_cancel(
        &mut reader2,
        &writer2,
        &chat,
        "c1",
        3,
        Duration::from_secs(5),
        Duration::from_secs(1),
        Some(&mut cancel_rx2),
    )
    .await;
    assert!(matches!(res2, Err(ProtocolError::Timeout)));
    assert!(start2.elapsed() < Duration::from_millis(500));
}
