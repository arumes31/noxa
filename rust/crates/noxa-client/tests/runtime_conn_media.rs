//! Comprehensive integration tests for Phase 7 Wave 7D-1:
//! control connection (real loopback TLS 1.3 + TOFU + v2 bound auth + PoW +
//! handover + heartbeat + request correlation + drain abandonment + redaction),
//! transport QUIC/TCP racing & fallback, liveness probing, connection benchmark,
//! session control, voice/video/media control, stream diagnostics, managed
//! relay, positional audio, spoken names, media roster, and private calls.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_connectionbenchmark::{BenchmarkResult, Options as BenchmarkOptions, Progress};
use noxa_netproto::{
    AUTH_CHALLENGE_SCHEME_V2, AUTHORIZATION_MODEL_ROLES_V1, AudioStateSaved, AudioStateSet,
    AuthChallenge, AuthResponse, AuthSignature, Authenticate, AvatarData, AvatarGet, BAN_SAVED,
    BAN_UNCONFIRMED, CALL_STATE_ELSEWHERE, CAPABILITY_AUDIO_STATE, CAPABILITY_FAST_HEARTBEAT,
    CAPABILITY_HANDOVER, CAPABILITY_INGRESS_SHIELD, CAPABILITY_LOBBY_PRIVACY, CallParticipant,
    CallRequest, CallResult, CallSession, CallSignal, ChannelJoined, ClientInfoQuery, ClientMoved,
    ClientRemoved, Error as ProtoError, Frame, Goodbye, IceServer, IngressShieldSet,
    IngressShieldStatus, JoinChannel, KeyPublish, KickClient, MSG_AUDIO_STATE_SAVED,
    MSG_AUTH_CHALLENGE, MSG_AUTH_RESPONSE, MSG_AUTH_SIGNATURE, MSG_AUTHENTICATE, MSG_AVATAR_DATA,
    MSG_AVATAR_GET, MSG_CALL_REQUEST, MSG_CALL_RESULT, MSG_CHANNEL_INVITE_REQUEST,
    MSG_CHANNEL_INVITE_RESULT, MSG_CHANNEL_JOINED, MSG_CHANNEL_KEY, MSG_CHAT_KEY_BUNDLE,
    MSG_CHAT_SEND, MSG_CLIENT_INFO_QUERY, MSG_CLIENT_INFO_RESPONSE, MSG_CLIENT_MOVED,
    MSG_CLIENT_REMOVED, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_ERROR, MSG_FILE_LINK_RESPONSE,
    MSG_FILE_TRANSFER_INIT_RESPONSE, MSG_GOODBYE, MSG_HANDOVER_COMMIT, MSG_INGRESS_SHIELD,
    MSG_INGRESS_SHIELD_RESULT, MSG_JOIN_CHANNEL, MSG_KEY_PUBLISH, MSG_KEY_RESPONSE,
    MSG_MEDIA_CONTROL_SAVED, MSG_MEDIA_LIMITS_CHANGED, MSG_MEDIA_LIMITS_SAVED,
    MSG_MEDIA_LIMITS_SET, MSG_PING, MSG_PONG, MSG_POSITION_UPDATE, MSG_POW_CHALLENGE,
    MSG_PRIORITY_SPEAKER, MSG_RELAY_RESPONSE, MSG_ROLE_CHANNEL_CHANGE, MSG_SCREEN_SHARE,
    MSG_SERVER_CONFIG_QUERY, MSG_SERVER_CONFIG_RESPONSE, MSG_SERVER_CONFIG_SET,
    MSG_SERVER_INFO_QUERY, MSG_SERVER_INFO_RESPONSE, MSG_SERVER_RULES, MSG_SET_STATUS,
    MSG_SPOKEN_NAME_DATA, MSG_SPOKEN_NAME_GET, MSG_STATUS_SAVED, MSG_VIDEO_QUALITY,
    MSG_VIDEO_STREAM_CONTROL, MSG_VIDEO_STREAM_RESULT, MSG_VOICE_QUEUE_RESULT, MSG_VOICE_TELEMETRY,
    MSG_WEBHOOK_REQUEST, MSG_WEBHOOK_RESULT, MSG_WHISPER_SET, MediaControlSaved, MediaLimits,
    MediaLimitsChanged, MediaLimitsSaved, MessageType, MoveClient, POW_ALGORITHM, Ping, Pong,
    PowChallenge, RelayRequest, RelayResponse, ServerConfig, ServerInfoQuery, ServerRules,
    SetStatus, SpokenNameData, SpokenNameGet, StatusSaved, VideoSenderDiagnostics, VideoStream,
    VideoStreamControl, VideoStreamDiagnostics, VideoStreamResult, VoiceQueueRequest,
    VoiceQueueResult, VoiceReceiverDiagnostics, VoiceTelemetry, decode, encode, pow_solution_valid,
};
use rustls::ServerConfig as RustlsServerConfig;
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, DuplexStream, duplex};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use tokio_rustls::TlsAcceptor;
use zeroize::Zeroizing;

use noxa_client::e2ee::{
    DmTrustedDevice, MEDIA_KEY_CONTROL_KIND, MediaControlScope, MediaKeyRequest, open_dm, seal_dm,
    signed_e2e_key_record,
};
use noxa_client::identity::Identity;
use noxa_client::ratchet::ratchet_binding_for;
use noxa_client::runtime::{
    BoxFuture, CALL_FEATURE_SCREEN_SUB, CALL_FEATURES, CALL_SUB_SCREEN, CALL_SUB_SCREEN_REPLY,
    CallPeerKeyResolver, ConnCapabilities, ConnConfig, ConnError, ConnManager, ConnectCredentials,
    ConnectionBenchmarkManager, ConnectionBenchmarkRunner, DialedStream, ERR_SERVER_LOGIN_OUTDATED,
    EventSink, FrameSummary, MediaRoster, NoopQuicDialer, PositionalInput, PrivateCallDescription,
    QuicDialer, SaveDiagnosticOutcome, StreamDiagnosticExporter, TofuHandshakeState, TransportKind,
    answer_challenge, apply_connection_lobby_privacy, apply_lobby_privacy_many,
    call_participant_visible, can_drain_request, connection_security, decode_media_limits_changed,
    dial_pinned, get_ice_servers, get_media_limits, get_relay_lease, get_server_config,
    get_spoken_name, has_complete_auth_media_limits, ingress_shield, is_private_call_read,
    is_shield_read, is_stream_diagnostics_read, join_channel_acknowledged,
    kick_client_acknowledged, login_reason_retryable, login_reason_terminal, login_signer,
    move_client_acknowledged, open_private_call_description,
    open_private_call_description_for_conn, positional_input_path, private_call, probe_connections,
    publish_position, read_failure_summary, read_frame_async, read_positional_input,
    recommended_update, refresh_relay, report_voice_diagnostics, revoke_relay,
    save_stream_diagnostics, send_ice_candidate, send_private_call_description,
    send_private_call_screen_reply, send_webrtc_answer, session_info_with_version, set_audio_state,
    set_media_limits, set_priority_speaker, set_screen_share_quality, set_server_config,
    set_stream_video_quality, set_video_quality, stop_private_call, stream_diagnostics,
    supports_stream_codec, supports_stream_codec_refresh, supports_stream_diagnostics,
    supports_stream_hevc, supports_stream_receiver_recovery, supports_stream_source_quality,
    supports_stream_video_quality, valid_call_description_shape, valid_client_hevc_level,
    valid_client_video_codecs, valid_private_call_payload, validate_media_control_reply,
    video_stream_control, voice_queue, whisper_set, write_frame_async,
};
use noxa_client::tofu::{KnownServers, TrustStatus};

fn temp_dir(label: &str) -> PathBuf {
    let mut rnd = [0u8; 8];
    getrandom::fill(&mut rnd).expect("entropy");
    let dir = std::env::temp_dir().join(format!("noxa-w7d1-{label}-{}", hex::encode(rnd)));
    fs::create_dir_all(&dir).expect("mkdir");
    dir
}

struct RecordingSink {
    events: Mutex<Vec<(String, Value)>>,
}

impl RecordingSink {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            events: Mutex::new(Vec::new()),
        })
    }

    fn count(&self, name: &str) -> usize {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .count()
    }

    fn all(&self, name: &str) -> Vec<Value> {
        self.events
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.clone())
            .collect()
    }
}

impl EventSink for RecordingSink {
    fn emit(&self, name: &str, payload: Value) {
        self.events.lock().unwrap().push((name.to_owned(), payload));
    }
}

fn attach_duplex(cm: &Arc<ConnManager>) -> (u64, DuplexStream) {
    let (client_end, server_end) = duplex(64 * 1024);
    let epoch = cm.attach_stream(DialedStream {
        stream: Box::new(client_end),
        transport: TransportKind::TcpTls,
        remote_addr: Some("127.0.0.1:9987".to_owned()),
    });
    (epoch, server_end)
}

fn spawn_tls_server_cert(dir: &Path) -> (TlsAcceptor, String) {
    let (cert, fp) = noxa_tlscert::ensure(dir, None, None, &["127.0.0.1"]).expect("cert");
    let provider = Arc::new(noxa_tlscert::provider());
    let server_cfg = RustlsServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("tls13")
        .with_no_client_auth()
        .with_single_cert(cert.chain, cert.key)
        .expect("single cert");
    (TlsAcceptor::from(Arc::new(server_cfg)), fp)
}

// --- 1. Real Loopback TLS 1.3 + TOFU + Auth v2 + PoW + Heartbeat + Request/Response + Disconnect ---

#[tokio::test]
async fn real_loopback_tls13_auth_v2_pow_tofu_heartbeat_request_and_goodbye() {
    let dir = temp_dir("tls13-full");
    let (acceptor, server_fp) = spawn_tls_server_cert(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();

    let got_key_publish = Arc::new(AtomicBool::new(false));
    let got_ping = Arc::new(AtomicBool::new(false));
    let got_goodbye = Arc::new(AtomicBool::new(false));

    let srv_fp = server_fp.clone();
    let srv_kp = Arc::clone(&got_key_publish);
    let srv_ping = Arc::clone(&got_ping);
    let srv_bye = Arc::clone(&got_goodbye);

    let server_task = tokio::spawn(async move {
        // Handle 2 connections: first with PoW + AuthChallenge v2 + heartbeat + config + goodbye;
        // second verifies TOFU pin is already known.
        for conn_idx in 0..2 {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut tls = acceptor.accept(tcp).await.expect("tls accept");

            let f1 = read_frame_async(&mut tls).await.expect("auth1");
            assert_eq!(MessageType(f1.msg_type), MSG_AUTHENTICATE);
            let auth1 = decode::<Authenticate>(Some(&f1)).expect("decode auth1");
            assert_eq!(
                auth1.authorization_models,
                vec![AUTHORIZATION_MODEL_ROLES_V1]
            );

            if conn_idx == 0 {
                // Issue a real 6-bit PoW challenge first.
                let prefix = vec![0x42u8; 16];
                let pow = PowChallenge {
                    algorithm: POW_ALGORITHM.to_owned(),
                    prefix: prefix.clone(),
                    difficulty: 6,
                    expires_in: 60,
                };
                write_frame_async(&mut tls, &encode(MSG_POW_CHALLENGE, &pow).unwrap())
                    .await
                    .unwrap();

                let f_pow = read_frame_async(&mut tls).await.expect("auth pow");
                let auth_pow = decode::<Authenticate>(Some(&f_pow)).expect("decode auth pow");
                assert!(pow_solution_valid(&prefix, auth_pow.pow_nonce, 6));
            }

            // Issue v2 bound AuthChallenge.
            let challenge_bytes = vec![0xABu8; 32];
            let ch = AuthChallenge {
                challenge: challenge_bytes.clone(),
                scheme: AUTH_CHALLENGE_SCHEME_V2.to_owned(),
            };
            write_frame_async(&mut tls, &encode(MSG_AUTH_CHALLENGE, &ch).unwrap())
                .await
                .unwrap();

            let f_sig = read_frame_async(&mut tls).await.expect("sig");
            assert_eq!(MessageType(f_sig.msg_type), MSG_AUTH_SIGNATURE);
            let sig = decode::<AuthSignature>(Some(&f_sig)).expect("decode sig");
            let binding = ratchet_binding_for(&srv_fp, "").expect("binding");
            noxa_auth::verify_login_challenge(
                &sig.public_key,
                &binding,
                &challenge_bytes,
                &sig.signature,
            )
            .expect("verify v2 bound login signature");

            let resp = AuthResponse {
                ok: true,
                guest: true,
                client_id: format!("c-{conn_idx}"),
                unique_id: sig.unique_id,
                nickname: "Alice".to_owned(),
                authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
                capabilities: vec![
                    CAPABILITY_FAST_HEARTBEAT.to_owned(),
                    CAPABILITY_INGRESS_SHIELD.to_owned(),
                    CAPABILITY_LOBBY_PRIVACY.to_owned(),
                    CAPABILITY_AUDIO_STATE.to_owned(),
                ],
                motd: "Welcome to Rust noXa".to_owned(),
                resume_token: "resume-secret-1".to_owned(),
                media_limits: Some(MediaLimits {
                    video_max_bitrate: 4_000_000,
                    video_max_width: 1920,
                    video_max_height: 1080,
                }),
                media_limits_revision: 1,
                ..Default::default()
            };
            write_frame_async(&mut tls, &encode(MSG_AUTH_RESPONSE, &resp).unwrap())
                .await
                .unwrap();

            // Expect E2EE KeyPublish immediately before connection is installed.
            let f_kp = read_frame_async(&mut tls).await.expect("key publish");
            assert_eq!(MessageType(f_kp.msg_type), MSG_KEY_PUBLISH);
            let kp = decode::<KeyPublish>(Some(&f_kp)).expect("decode kp");
            assert!(!kp.public_key.is_empty());
            srv_kp.store(true, Ordering::SeqCst);

            // Process frames until Goodbye or EOF.
            while let Ok(frame) = read_frame_async(&mut tls).await {
                match MessageType(frame.msg_type) {
                    MSG_PING => {
                        srv_ping.store(true, Ordering::SeqCst);
                        let _ =
                            write_frame_async(&mut tls, &encode(MSG_PONG, &Pong).unwrap()).await;
                    }
                    MSG_SERVER_CONFIG_QUERY => {
                        let cfg = ServerConfig {
                            max_clients: 64,
                            client_timeout_seconds: 60,
                            opus_bitrate: 64_000,
                            opus_fec: true,
                            opus_dtx: false,
                            opus_stereo: true,
                            media_limits_management: true,
                        };
                        let _ = write_frame_async(
                            &mut tls,
                            &encode(MSG_SERVER_CONFIG_RESPONSE, &cfg).unwrap(),
                        )
                        .await;
                    }
                    MSG_GOODBYE => {
                        let _ = decode::<Goodbye>(Some(&frame));
                        srv_bye.store(true, Ordering::SeqCst);
                        break;
                    }
                    _ => {}
                }
            }
        }
    });

    let ks_path = dir.join("known_servers.json");
    let ks = Arc::new(KnownServers::load_at(&ks_path));
    let id = Identity::generate("Alice").expect("id");

    let cm = ConnManager::new(ConnConfig {
        tab_id: "tab-1".to_owned(),
        known_servers: Some(Arc::clone(&ks)),
        identity: Some(id.clone()),
        heartbeat_interval: Duration::from_millis(50),
        read_timeout: Duration::from_secs(5),
        ..Default::default()
    });

    cm.connect_named(ConnectCredentials {
        addr: addr.clone(),
        nickname: "Alice".to_owned(),
        ..Default::default()
    })
    .await
    .expect("first connect");

    assert!(cm.connected());
    let sec = cm.security_snapshot();
    assert!(sec.tls_used);
    assert_eq!(sec.fingerprint, server_fp);
    assert!(sec.new_server);
    let validity = cm.certificate_validity_snapshot();
    assert!(validity.trusted);
    assert!(validity.not_before.is_some());
    assert!(validity.not_after.is_some());
    assert_eq!(cm.motd_snapshot(), "Welcome to Rust noXa");
    assert_eq!(
        ks.verify(&addr, &server_fp).expect("verify"),
        TrustStatus::Ok
    );

    // Exercise typed request/response over the live TLS 1.3 connection.
    // Once get_server_config succeeds, the server has necessarily already
    // read and validated the establishment MSG_KEY_PUBLISH frame.
    let cfg = get_server_config(&cm).await.expect("get server config");
    assert!(got_key_publish.load(Ordering::SeqCst));
    assert_eq!(cfg.max_clients, 64);
    assert_eq!(cfg.opus_bitrate, 64_000);

    // Wait briefly for at least one heartbeat Ping -> Pong roundtrip.
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(got_ping.load(Ordering::SeqCst));

    cm.disconnect().await;
    assert!(!cm.connected());
    assert!(!cm.certificate_validity_snapshot().trusted);

    // Second connect with the same TOFU store sees new_server == false.
    let cm2 = ConnManager::new(ConnConfig {
        known_servers: Some(Arc::clone(&ks)),
        identity: Some(id),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    cm2.connect_named(ConnectCredentials {
        addr: addr.clone(),
        nickname: "Alice".to_owned(),
        ..Default::default()
    })
    .await
    .expect("second connect");
    let sec2 = cm2.security_snapshot();
    assert!(sec2.tls_used);
    assert!(!sec2.new_server);
    assert_eq!(sec2.fingerprint, server_fp);
    cm2.disconnect().await;

    server_task.await.expect("server");
    assert!(got_goodbye.load(Ordering::SeqCst));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tofu_fingerprint_mismatch_and_corrupt_store_fail_closed_no_plaintext_downgrade() {
    let dir = temp_dir("tofu-failclosed");
    let (acceptor, presented_fp) = spawn_tls_server_cert(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr").to_string();

    let server_task = tokio::spawn(async move {
        for _ in 0..2 {
            let (tcp, _) = listener.accept().await.expect("accept");
            let _ = acceptor.accept(tcp).await;
        }
    });

    // Case 1: Mismatched pin -> FingerprintMismatch, reconnect_terminal, presented fp retained, validity untrusted.
    let ks = Arc::new(KnownServers::load_at(dir.join("known.json")));
    ks.trust(&addr, &noxa_tlscert::fingerprint_der(b"old-cert"))
        .expect("seed pin");
    let cm = ConnManager::new(ConnConfig {
        known_servers: Some(Arc::clone(&ks)),
        allow_plaintext: true, // MUST NOT downgrade pinned server!
        identity: Some(Identity::generate("Bob").unwrap()),
        ..Default::default()
    });
    let err = cm
        .connect_named(ConnectCredentials {
            addr: addr.clone(),
            nickname: "Bob".to_owned(),
            ..Default::default()
        })
        .await
        .expect_err("must reject changed cert");
    assert!(err.is_fingerprint_mismatch(), "got {err:?}");
    assert!(cm.reconnect_terminal());
    let sec = cm.security_snapshot();
    assert!(sec.tls_used);
    assert_eq!(sec.fingerprint, presented_fp);
    assert!(!sec.new_server);
    assert!(!cm.certificate_validity_snapshot().trusted);

    // Case 2: Corrupt trust store -> TrustStoreUnavailable, no plaintext downgrade.
    let bad_path = dir.join("corrupt.json");
    fs::write(&bad_path, "{bad json").unwrap();
    let bad_ks = Arc::new(KnownServers::load_at(&bad_path));
    let cm2 = ConnManager::new(ConnConfig {
        known_servers: Some(bad_ks),
        allow_plaintext: true,
        ..Default::default()
    });
    let err2 = cm2
        .dial_endpoint(&addr, &addr)
        .await
        .expect_err("must fail closed");
    assert!(err2.is_trust_store_unavailable(), "got {err2:?}");

    server_task.await.expect("server");

    // Case 3: Plaintext dev server — allowed ONLY when unpinned, refused when pinned.
    let plain_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind plain");
    let plain_addr = plain_listener.local_addr().unwrap().to_string();
    let plain_srv = tokio::spawn(async move {
        // 1st attempt: TLS ClientHello fails; 2nd attempt: plaintext succeeds;
        // 3rd attempt (pinned): TLS fails and NO 4th attempt should happen.
        for i in 0..3 {
            let (mut s, _) = plain_listener.accept().await.unwrap();
            if i != 1 {
                let _ = s.write_all(b"not tls\n").await;
            }
        }
    });
    let ks_plain = Arc::new(KnownServers::load_at(dir.join("plain_known.json")));
    let cm_plain = ConnManager::new(ConnConfig {
        known_servers: Some(Arc::clone(&ks_plain)),
        allow_plaintext: true,
        ..Default::default()
    });
    let dialed = cm_plain
        .dial_endpoint(&plain_addr, &plain_addr)
        .await
        .expect("unpinned dev server plaintext fallback");
    assert_eq!(dialed.transport, TransportKind::Plaintext);
    drop(dialed);

    // Now pin plain_addr over TLS and ensure plaintext fallback is refused.
    ks_plain
        .trust(&plain_addr, &noxa_tlscert::fingerprint_der(b"pinned"))
        .unwrap();
    let err_pinned = cm_plain
        .dial_endpoint(&plain_addr, &plain_addr)
        .await
        .expect_err("pinned server must refuse plaintext fallback");
    assert!(
        err_pinned
            .to_string()
            .contains("refusing plaintext fallback")
    );
    plain_srv.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

// --- 2. Update Handover Standby/Commit + Challenge & Login Reason Helpers ---

#[tokio::test]
async fn update_handover_standby_commit_and_cancel() {
    let dir = temp_dir("handover");
    let (acceptor, _fp) = spawn_tls_server_cert(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let srv = tokio::spawn(async move {
        for accept_commit in [true, false] {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(tcp).await.unwrap();
            let f = read_frame_async(&mut tls).await.unwrap();
            let auth = decode::<Authenticate>(Some(&f)).unwrap();
            assert!(auth.handover);
            // Send standby response
            let standby = AuthResponse {
                ok: true,
                standby: true,
                ..Default::default()
            };
            write_frame_async(&mut tls, &encode(MSG_AUTH_RESPONSE, &standby).unwrap())
                .await
                .unwrap();
            if accept_commit {
                let commit = read_frame_async(&mut tls).await.unwrap();
                assert_eq!(MessageType(commit.msg_type), MSG_HANDOVER_COMMIT);
                let final_resp = AuthResponse {
                    ok: true,
                    client_id: "c-handover".to_owned(),
                    unique_id: "u-handover".to_owned(),
                    authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
                    capabilities: vec![CAPABILITY_HANDOVER.to_owned()],
                    resume_token: "tok-2".to_owned(),
                    ..Default::default()
                };
                write_frame_async(&mut tls, &encode(MSG_AUTH_RESPONSE, &final_resp).unwrap())
                    .await
                    .unwrap();
                let _ = read_frame_async(&mut tls).await; // KeyPublish
            }
        }
    });

    let ks = Arc::new(KnownServers::load_at(dir.join("known.json")));
    let id = Identity::generate("Handover").unwrap();
    let cm = ConnManager::new(ConnConfig {
        known_servers: Some(Arc::clone(&ks)),
        identity: Some(id.clone()),
        handover_begin: Some(Arc::new(|| true)),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    cm.connect_named(ConnectCredentials {
        addr: addr.clone(),
        nickname: "Handover".to_owned(),
        ..Default::default()
    })
    .await
    .expect("handover commit");
    assert!(cm.handover_committed());
    cm.disconnect().await;

    // Cancelled handover does not commit.
    let cm2 = ConnManager::new(ConnConfig {
        known_servers: Some(ks),
        identity: Some(id),
        handover_begin: Some(Arc::new(|| false)),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let err = cm2
        .connect_named(ConnectCredentials {
            addr,
            nickname: "Handover".to_owned(),
            ..Default::default()
        })
        .await
        .expect_err("cancelled handover");
    assert_eq!(err.to_string(), "update handover cancelled");
    assert!(!cm2.handover_committed());

    srv.await.unwrap();
    let _ = fs::remove_dir_all(&dir);

    // Verify challenge scheme gating & terminal/retryable classifications.
    let signer = login_signer(Identity::generate("Signer").unwrap());
    let old_ch = AuthChallenge {
        challenge: vec![1u8; 32],
        scheme: "legacy-v1".to_owned(),
    };
    let err = answer_challenge(&old_ch, "tls-sha256:abcd", &signer).unwrap_err();
    assert_eq!(err, ERR_SERVER_LOGIN_OUTDATED);
    assert!(login_reason_terminal(&err));
    assert!(login_reason_retryable("internal error"));
    assert!(login_reason_retryable(
        "server is restarting; try again in 5 seconds"
    ));
    assert!(!login_reason_retryable("invalid password"));
    assert_eq!(
        connection_security(false, "", false),
        "PLAINTEXT — traffic is NOT encrypted"
    );
    assert!(connection_security(true, "aa:bb", true).contains("new server fingerprint pinned"));
}

// --- 3. QUIC/TCP Racing & Fallback (`dial_pinned`) ---

struct MockQuicDialer {
    mode: MockQuicMode,
}

enum MockQuicMode {
    Success { fp: String },
    Mismatch,
}

impl QuicDialer for MockQuicDialer {
    fn dial_quic<'a>(
        &'a self,
        _addr: &'a str,
        _tls_config: rustls::ClientConfig,
        state: Arc<Mutex<TofuHandshakeState>>,
    ) -> BoxFuture<'a, Result<DialedStream, ConnError>> {
        Box::pin(async move {
            match &self.mode {
                MockQuicMode::Success { fp } => {
                    state.lock().unwrap().fingerprint = fp.clone();
                    let (a, _b) = duplex(1024);
                    Ok(DialedStream {
                        stream: Box::new(a),
                        transport: TransportKind::Quic,
                        remote_addr: Some("127.0.0.1:9987".to_owned()),
                    })
                }
                MockQuicMode::Mismatch => {
                    let err = ConnError::Tofu(noxa_client::tofu::TofuError::FingerprintMismatch);
                    state.lock().unwrap().trust_err = Some(err.clone());
                    Err(err)
                }
            }
        })
    }
}

#[tokio::test]
async fn quic_race_preference_mismatch_final_and_tcp_fallback() {
    let dir = temp_dir("quic-race");
    let (acceptor, tcp_fp) = spawn_tls_server_cert(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let tcp_accepts = Arc::new(AtomicUsize::new(0));
    let accepts_srv = Arc::clone(&tcp_accepts);
    let srv = tokio::spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await {
            accepts_srv.fetch_add(1, Ordering::SeqCst);
            let _ = acceptor.accept(tcp).await;
        }
    });

    // 1. Working QUIC wins within head-start without touching TCP.
    let q_ok: Arc<dyn QuicDialer> = Arc::new(MockQuicDialer {
        mode: MockQuicMode::Success { fp: tcp_fp.clone() },
    });
    let res = dial_pinned(
        &addr,
        None,
        &addr,
        true,
        Duration::from_secs(2),
        Duration::from_secs(2),
        Some(q_ok),
    )
    .await;
    assert_eq!(res.stream.as_ref().unwrap().transport, TransportKind::Quic);
    assert_eq!(tcp_accepts.load(Ordering::SeqCst), 0);

    // 2. QUIC fingerprint mismatch is final and does NOT fall back to TCP.
    let q_bad: Arc<dyn QuicDialer> = Arc::new(MockQuicDialer {
        mode: MockQuicMode::Mismatch,
    });
    let res_bad = dial_pinned(
        &addr,
        None,
        &addr,
        true,
        Duration::from_secs(2),
        Duration::from_secs(2),
        Some(q_bad),
    )
    .await;
    assert!(res_bad.err.as_ref().unwrap().is_fingerprint_mismatch());
    assert_eq!(tcp_accepts.load(Ordering::SeqCst), 0);

    // 3. NoopQuicDialer falls back immediately to real TCP/TLS 1.3.
    let q_noop: Arc<dyn QuicDialer> = Arc::new(NoopQuicDialer);
    let res_tcp = dial_pinned(
        &addr,
        None,
        &addr,
        true,
        Duration::from_secs(2),
        Duration::from_secs(2),
        Some(q_noop),
    )
    .await;
    assert_eq!(
        res_tcp.stream.as_ref().unwrap().transport,
        TransportKind::TcpTls
    );
    assert_eq!(res_tcp.fingerprint, tcp_fp);
    assert_eq!(tcp_accepts.load(Ordering::SeqCst), 1);

    let summary = read_failure_summary(
        TransportKind::Quic,
        &std::io::Error::new(std::io::ErrorKind::ConnectionReset, "203.0.113.7:9987"),
    );
    assert!(summary.starts_with("transport=quic "));
    assert!(!summary.contains("203.0.113.7"));

    srv.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

// --- 4. Liveness Probe (`probe_liveness` & `probe_connections`) ---

#[tokio::test]
async fn liveness_probe_closes_silent_peer_and_keeps_live_peer() {
    // Disconnected manager returns false.
    let empty_cm = ConnManager::new(ConnConfig::default());
    assert!(!empty_cm.probe_liveness(Duration::from_millis(100)).await);

    // Silent peer closes quickly under probe timeout despite 1-hour read timeout.
    let cm_silent = ConnManager::new(ConnConfig {
        read_timeout: Duration::from_secs(3600),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, mut server_silent) = attach_duplex(&cm_silent);
    let silent_task = tokio::spawn(async move {
        let f = read_frame_async(&mut server_silent).await.unwrap();
        assert_eq!(MessageType(f.msg_type), MSG_PING);
        tokio::time::sleep(Duration::from_secs(5)).await;
    });
    let start = tokio::time::Instant::now();
    assert!(cm_silent.probe_liveness(Duration::from_millis(120)).await);
    while cm_silent.connected() && start.elapsed() < Duration::from_secs(2) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!cm_silent.connected());
    assert!(start.elapsed() < Duration::from_secs(2));
    silent_task.abort();

    // Live peer answering Ping with Pong survives probe.
    let cm_live = ConnManager::new(ConnConfig {
        read_timeout: Duration::from_secs(3600),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep2, mut server_live) = attach_duplex(&cm_live);
    let live_task = tokio::spawn(async move {
        if let Ok(f) = read_frame_async(&mut server_live).await
            && MessageType(f.msg_type) == MSG_PING
        {
            let _ = write_frame_async(&mut server_live, &encode(MSG_PONG, &Pong).unwrap()).await;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    });
    assert_eq!(
        probe_connections(&[Arc::clone(&cm_live), empty_cm]).await,
        1
    );
    tokio::time::sleep(Duration::from_millis(350)).await;
    assert!(cm_live.connected());
    cm_live.disconnect().await;
    live_task.abort();
}

#[tokio::test]
async fn a_dead_connection_does_not_hold_up_the_check_of_the_others() {
    let config = || ConnConfig {
        heartbeat_interval: Duration::ZERO,
        write_timeout: Duration::from_secs(60),
        ..Default::default()
    };
    // Nobody reads and nothing more fits in: the ping waits.
    let cm_dead = ConnManager::new(config());
    let (client_end, _dead_server) = duplex(1);
    cm_dead.attach_stream(DialedStream {
        stream: Box::new(client_end),
        transport: TransportKind::TcpTls,
        remote_addr: None,
    });
    let cm_live = ConnManager::new(config());
    let (_epoch, mut live_server) = attach_duplex(&cm_live);
    let check = tokio::spawn(async move { probe_connections(&[cm_dead, cm_live]).await });
    let ping = tokio::time::timeout(Duration::from_secs(3), read_frame_async(&mut live_server));
    let ping = ping.await.expect("checked at once").unwrap();
    assert_eq!(MessageType(ping.msg_type), MSG_PING);
    check.abort();
}

// --- 5. Request Correlation, Drain Abandonment, Legacy Errors & Debug Redaction ---

#[tokio::test]
async fn request_correlation_origin_errors_drain_and_redaction() {
    let sink = RecordingSink::new();
    let cm = ConnManager::new(ConnConfig {
        sink: Some(sink.clone()),
        heartbeat_interval: Duration::ZERO,
        read_timeout: Duration::from_secs(5),
        request_drain_timeout: Duration::from_millis(150),
        ..Default::default()
    });
    let (epoch, mut server) = attach_duplex(&cm);

    // Concurrent requests with distinct reply types + correlated origin error.
    let cm_a = Arc::clone(&cm);
    let cm_b = Arc::clone(&cm);
    let req_a = tokio::spawn(async move {
        cm_a.request(
            MSG_SERVER_INFO_QUERY,
            MSG_SERVER_INFO_RESPONSE,
            &ServerInfoQuery {},
            Duration::from_secs(2),
        )
        .await
    });
    let req_b = tokio::spawn(async move {
        cm_b.request(
            MSG_CLIENT_INFO_QUERY,
            MSG_CLIENT_INFO_RESPONSE,
            &ClientInfoQuery::default(),
            Duration::from_secs(2),
        )
        .await
    });

    let f1 = read_frame_async(&mut server).await.unwrap();
    let f2 = read_frame_async(&mut server).await.unwrap();
    assert_ne!(f1.msg_type, f2.msg_type);

    // Send unmatched fire-and-forget error: must NOT fail req_a or req_b, emits global servererror.
    write_frame_async(
        &mut server,
        &encode(
            MSG_ERROR,
            &ProtoError {
                code: 5,
                message: "chat failed".to_owned(),
                origin_type: MSG_CHAT_SEND.raw(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();

    // Fail f2 with correlated error, succeed f1.
    write_frame_async(
        &mut server,
        &encode(
            MSG_ERROR,
            &ProtoError {
                code: 4,
                message: "second denied".to_owned(),
                origin_type: f2.msg_type,
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let reply1 = if MessageType(f1.msg_type) == MSG_SERVER_INFO_QUERY {
        Frame::new(MSG_SERVER_INFO_RESPONSE.raw(), b"{}".to_vec())
    } else {
        Frame::new(MSG_CLIENT_INFO_RESPONSE.raw(), b"{}".to_vec())
    };
    write_frame_async(&mut server, &reply1).await.unwrap();

    let res_a = req_a.await.unwrap();
    let res_b = req_b.await.unwrap();
    assert!(res_a.is_ok() ^ res_b.is_ok());
    assert_eq!(sink.count("servererror"), 1);

    // Read-only request timeout preserves connection, rejects immediate same-type retry,
    // and drains when late reply arrives!
    let timed_out = cm
        .request(
            MSG_AVATAR_GET,
            MSG_AVATAR_DATA,
            &AvatarGet::default(),
            Duration::from_millis(30),
        )
        .await;
    assert!(matches!(timed_out, Err(ConnError::Timeout(_))));
    let _ = read_frame_async(&mut server).await.unwrap();
    assert!(cm.connected());

    let retry = cm
        .request(
            MSG_AVATAR_GET,
            MSG_AVATAR_DATA,
            &AvatarGet::default(),
            Duration::from_millis(100),
        )
        .await;
    assert!(matches!(retry, Err(ConnError::PendingRequestExists(_))));

    // Late reply drains the abandoned slot.
    write_frame_async(
        &mut server,
        &encode(
            MSG_AVATAR_DATA,
            &AvatarData {
                unique_id: "old".to_owned(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    // Barrier Ping -> Pong confirms drain processed.
    write_frame_async(&mut server, &encode(MSG_PING, &Ping).unwrap())
        .await
        .unwrap();
    let pong = read_frame_async(&mut server).await.unwrap();
    assert_eq!(MessageType(pong.msg_type), MSG_PONG);

    // Issue a second MSG_AVATAR_GET after drain to prove the abandoned slot was cleared.
    let cm_after_drain = Arc::clone(&cm);
    let second_req = tokio::spawn(async move {
        cm_after_drain
            .request(
                MSG_AVATAR_GET,
                MSG_AVATAR_DATA,
                &AvatarGet::default(),
                Duration::from_secs(2),
            )
            .await
    });
    let f_second = read_frame_async(&mut server).await.unwrap();
    assert_eq!(MessageType(f_second.msg_type), MSG_AVATAR_GET);
    write_frame_async(
        &mut server,
        &encode(
            MSG_AVATAR_DATA,
            &AvatarData {
                unique_id: "new".to_owned(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    let second_frame = second_req
        .await
        .unwrap()
        .expect("second avatar get succeeds");
    let second_avatar = decode::<AvatarData>(Some(&second_frame)).unwrap();
    assert_eq!(second_avatar.unique_id, "new");

    // Stale epoch dispatch_from is ignored.
    cm.dispatch_from(
        epoch.wrapping_add(99),
        encode(
            MSG_ERROR,
            &ProtoError {
                code: 9,
                message: "stale".to_owned(),
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await;
    assert!(cm.connected());

    // Legacy Error (origin_type == 0) closes the connection and emits servererror + disconnected.
    write_frame_async(
        &mut server,
        &encode(
            MSG_ERROR,
            &ProtoError {
                code: 1,
                message: "legacy boom".to_owned(),
                origin_type: 0,
                ..Default::default()
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(!cm.connected());
    assert_eq!(sink.count("disconnected"), 1);

    // Verify redaction of all 17 sensitive frame types + UTF-8-safe truncation > 4000 bytes.
    let redact_sink = RecordingSink::new();
    let cm_r = ConnManager::new(ConnConfig {
        sink: Some(redact_sink.clone()),
        debug_frames: true,
        ..Default::default()
    });
    let sensitive = [
        MSG_AUTHENTICATE,
        MSG_AUTH_RESPONSE,
        MSG_AUTH_SIGNATURE,
        MSG_JOIN_CHANNEL,
        MSG_ROLE_CHANNEL_CHANGE,
        MSG_CHANNEL_INVITE_REQUEST,
        MSG_CHANNEL_INVITE_RESULT,
        MSG_RELAY_RESPONSE,
        MSG_DEVICE_REQUEST,
        MSG_DEVICE_RESULT,
        MSG_FILE_TRANSFER_INIT_RESPONSE,
        MSG_FILE_LINK_RESPONSE,
        MSG_WEBHOOK_REQUEST,
        MSG_WEBHOOK_RESULT,
        MSG_CHANNEL_KEY,
        MSG_CHAT_KEY_BUNDLE,
        MSG_KEY_RESPONSE,
    ];
    for mt in sensitive {
        cm_r.tee_frame_if_enabled("in", &Frame::new(mt.raw(), b"secret-token".to_vec()), true);
    }
    let summaries = redact_sink.all("debug_frame");
    assert_eq!(summaries.len(), sensitive.len());
    for s in &summaries {
        let fs: FrameSummary = serde_json::from_value(s.clone()).unwrap();
        assert_eq!(fs.payload, "[authentication material redacted]");
    }
    // Multi-byte UTF-8 > 4000 bytes must truncate cleanly without panicking.
    let big_utf8 = "é".repeat(2500); // 5000 bytes
    cm_r.tee_frame_if_enabled(
        "out",
        &Frame::new(MSG_CHAT_SEND.raw(), big_utf8.into_bytes()),
        true,
    );
    let last: FrameSummary =
        serde_json::from_value(redact_sink.all("debug_frame").pop().unwrap()).unwrap();
    assert!(last.payload.ends_with('…'));
    assert!(last.payload.len() <= 4003);

    // can_drain_request coverage
    assert!(can_drain_request(MSG_AVATAR_GET, b"{}"));
    assert!(can_drain_request(MSG_SPOKEN_NAME_GET, b"{}"));
    assert!(can_drain_request(MSG_INGRESS_SHIELD, br#"{"override":""}"#));
    assert!(!can_drain_request(
        MSG_INGRESS_SHIELD,
        br#"{"override":"on"}"#
    ));
    assert!(can_drain_request(
        MSG_VIDEO_STREAM_CONTROL,
        br#"{"action":"diagnostics"}"#
    ));
    assert!(!can_drain_request(
        MSG_VIDEO_STREAM_CONTROL,
        br#"{"action":"publish"}"#
    ));
    assert!(can_drain_request(MSG_CALL_REQUEST, br#"{"action":"get"}"#));
    assert!(!can_drain_request(
        MSG_CALL_REQUEST,
        br#"{"action":"signal"}"#
    ));
}

// --- 6. Connection Benchmark Lifecycle ---

struct StubBenchmarkRunner {
    fail_with: Option<String>,
    seen_opts: Arc<Mutex<Option<BenchmarkOptions>>>,
    wait_cancel: bool,
}

impl ConnectionBenchmarkRunner for StubBenchmarkRunner {
    fn run<'a>(
        &'a self,
        options: BenchmarkOptions,
        mut cancel: watch::Receiver<bool>,
        progress: Arc<dyn Fn(Progress) + Send + Sync>,
    ) -> BoxFuture<'a, Result<BenchmarkResult, String>> {
        let fail = self.fail_with.clone();
        let seen = Arc::clone(&self.seen_opts);
        let wait_cancel = self.wait_cancel;
        Box::pin(async move {
            *seen.lock().unwrap() = Some(options);
            progress(Progress {
                phase: "running".to_owned(),
                elapsed_seconds: 1,
            });
            if wait_cancel {
                let _ = cancel.wait_for(|&c| c).await;
                return Err("cancelled".to_owned());
            }
            if let Some(msg) = fail {
                return Err(msg);
            }
            Ok(BenchmarkResult::default())
        })
    }
}

#[tokio::test]
async fn connection_benchmark_scoping_e2ee_rejection_and_error_sanitization() {
    let cm = ConnManager::new(ConnConfig {
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, _srv) = attach_duplex(&cm);
    let fp = "ab".repeat(32);

    // Plaintext rejected
    let mgr_plain = ConnectionBenchmarkManager::new(Arc::new(StubBenchmarkRunner {
        fail_with: None,
        seen_opts: Arc::new(Mutex::new(None)),
        wait_cancel: false,
    }));
    assert!(
        mgr_plain
            .start("a", Arc::clone(&cm), Zeroizing::new("pw".to_owned()))
            .is_err()
    );

    // Media E2EE rejected
    cm.set_tls_metadata_for_test(true, &fp, false);
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "c1",
        "u1",
        "d1",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities {
            media_e2ee: true,
            ..Default::default()
        },
    );
    let err_e2ee = mgr_plain
        .start("a", Arc::clone(&cm), Zeroizing::new("pw".to_owned()))
        .unwrap_err();
    assert!(err_e2ee.contains("connection_benchmark_unavailable_e2ee"));

    // Non-E2EE: single-flight, tab-scoped, cancel on tab or epoch change.
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "c1",
        "u1",
        "d1",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
    );
    let seen = Arc::new(Mutex::new(None));
    let mgr = ConnectionBenchmarkManager::new(Arc::new(StubBenchmarkRunner {
        fail_with: None,
        seen_opts: Arc::clone(&seen),
        wait_cancel: true,
    }));
    let st = mgr
        .start(
            "a",
            Arc::clone(&cm),
            Zeroizing::new("native-secret".to_owned()),
        )
        .expect("start benchmark");
    assert!(
        mgr.start("a", Arc::clone(&cm), Zeroizing::new(String::new()))
            .is_err()
    );
    assert!(mgr.status_for_tab("other", &st.id).is_err());
    assert!(mgr.cancel_for_tab("other", &st.id).is_err());
    mgr.cancel_for_tab("a", &st.id).expect("cancel");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(mgr.status_for_tab("a", &st.id).unwrap().phase, "cancelled");
    assert_eq!(
        seen.lock().unwrap().as_ref().unwrap().server_password,
        "native-secret"
    );

    // Error sanitization: raw address/credential never exposed.
    let mgr_err = ConnectionBenchmarkManager::new(Arc::new(StubBenchmarkRunner {
        fail_with: Some("dial 10.0.0.1 secret-credential failed".to_owned()),
        seen_opts: Arc::new(Mutex::new(None)),
        wait_cancel: false,
    }));
    let st2 = mgr_err
        .start("a", Arc::clone(&cm), Zeroizing::new(String::new()))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let final_st = mgr_err.status_for_tab("a", &st2.id).unwrap();
    assert_eq!(final_st.phase, "failed");
    assert!(!final_st.error.contains("10.0.0.1"));
    assert!(!final_st.error.contains("secret-credential"));
}

#[tokio::test]
async fn a_benchmark_run_waits_for_its_result_or_reason() {
    let cm = ConnManager::new(ConnConfig {
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, _srv) = attach_duplex(&cm);
    cm.set_tls_metadata_for_test(true, &"ab".repeat(32), false);
    let run = async |caps: ConnCapabilities, fail: Option<&str>| {
        let model = AUTHORIZATION_MODEL_ROLES_V1;
        cm.configure_session_for_test("127.0.0.1:9987", "c1", "u1", "d1", model, caps);
        let manager = ConnectionBenchmarkManager::new(Arc::new(StubBenchmarkRunner {
            fail_with: fail.map(str::to_owned),
            seen_opts: Arc::new(Mutex::new(None)),
            wait_cancel: false,
        }));
        manager
            .run("a", Arc::clone(&cm), Zeroizing::new(String::new()))
            .await
    };
    let plain = ConnCapabilities::default();
    assert_eq!(run(plain, None).await, Ok(BenchmarkResult::default()));
    let refused = run(plain, Some("dial 10.0.0.1")).await.unwrap_err();
    assert!(refused.contains("Echo Test") && !refused.contains("10.0.0.1"));
    let encrypted = ConnCapabilities {
        media_e2ee: true,
        ..plain
    };
    let refused = run(encrypted, None).await.unwrap_err();
    assert_eq!(refused, noxa_client::ERR_CONNECTION_BENCHMARK_E2EE_RUNTIME);
}

// --- 7. Session Control (Shield, Lobby Privacy, ServerConfig, SessionInfo, Member Ack) ---

#[tokio::test]
async fn session_control_shield_lobby_privacy_config_session_info_and_member_acks() {
    let cm = ConnManager::new(ConnConfig {
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, mut server) = attach_duplex(&cm);
    cm.set_tls_metadata_for_test(true, "aa:bb", false);
    cm.configure_session_for_test(
        "srv.example:9987",
        "self",
        "uid-1",
        "dev-1",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities {
            shield: true,
            lobby_privacy: true,
            devices: true,
            web_login: true,
            managed_relay: true,
            ..Default::default()
        },
    );

    // Session info + recommended update
    let info = session_info_with_version(&cm, "0.7.0");
    assert!(info.connected);
    assert!(info.mobile_available);
    assert_eq!(info.mobile_account_key, "srv.example:9987|uid-1");
    assert_eq!(recommended_update("0.8.0", "0.7.1"), "0.8.0");
    assert_eq!(recommended_update("0.8.0", "0.7.1-dev"), "");

    assert!(is_shield_read(MSG_INGRESS_SHIELD, br#"{"override":""}"#));
    assert!(!is_shield_read(MSG_INGRESS_SHIELD, br#"{"override":"on"}"#));
    assert!(ingress_shield(&cm, "invalid").await.is_err());

    let srv_task = tokio::spawn(async move {
        // 1. Ingress shield
        let f = read_frame_async(&mut server).await.unwrap();
        let req = decode::<IngressShieldSet>(Some(&f)).unwrap();
        assert_eq!(req.override_mode, "on");
        write_frame_async(
            &mut server,
            &encode(
                MSG_INGRESS_SHIELD_RESULT,
                &IngressShieldStatus {
                    mode: "manual".to_owned(),
                    override_mode: "on".to_owned(),
                    active: true,
                    until_unix: 0,
                    difficulty: 14,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 2. Lobby privacy
        let f = read_frame_async(&mut server).await.unwrap();
        let req = decode::<SetStatus>(Some(&f)).unwrap();
        assert!(req.privacy_only && req.hide_lobby_presence == Some(true));
        write_frame_async(
            &mut server,
            &encode(
                MSG_STATUS_SAVED,
                &StatusSaved {
                    hide_lobby_presence: Some(true),
                    client_id: "self".to_owned(),
                    status: "online".to_owned(),
                    message: String::new(),
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 3. ServerConfig set
        let f = read_frame_async(&mut server).await.unwrap();
        let cfg = decode::<ServerConfig>(Some(&f)).unwrap();
        write_frame_async(
            &mut server,
            &encode(MSG_SERVER_CONFIG_RESPONSE, &cfg).unwrap(),
        )
        .await
        .unwrap();

        // 4. JoinChannel ack
        let f = read_frame_async(&mut server).await.unwrap();
        let jc = decode::<JoinChannel>(Some(&f)).unwrap();
        assert!(jc.ack_requested);
        write_frame_async(
            &mut server,
            &encode(
                MSG_CHANNEL_JOINED,
                &ChannelJoined {
                    client_id: "self".to_owned(),
                    channel_id: 5,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 5. MoveClient ack
        let f = read_frame_async(&mut server).await.unwrap();
        let mv = decode::<MoveClient>(Some(&f)).unwrap();
        assert!(mv.ack_requested);
        write_frame_async(
            &mut server,
            &encode(
                MSG_CLIENT_MOVED,
                &ClientMoved {
                    client_id: "target".to_owned(),
                    channel_id: 7,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 6. KickClient ban saved + ban unconfirmed
        for persistence in [BAN_SAVED, BAN_UNCONFIRMED] {
            let f = read_frame_async(&mut server).await.unwrap();
            let kc = decode::<KickClient>(Some(&f)).unwrap();
            assert!(kc.ack_requested && kc.ban);
            write_frame_async(
                &mut server,
                &encode(
                    MSG_CLIENT_REMOVED,
                    &ClientRemoved {
                        client_id: "target".to_owned(),
                        from_server: false,
                        ban: true,
                        channel_id: 0,
                        persistence: persistence.to_owned(),
                        cleanup_pending: false,
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        }
    });

    let shield = ingress_shield(&cm, "on").await.expect("shield");
    assert!(shield.active && shield.difficulty == 14);

    apply_lobby_privacy_many(&[Arc::clone(&cm)], true)
        .await
        .expect("lobby privacy");
    // Second call with same value is a no-op!
    apply_connection_lobby_privacy(&cm, true)
        .await
        .expect("noop");

    let applied_cfg = set_server_config(
        &cm,
        ServerConfig {
            max_clients: 100,
            client_timeout_seconds: 60,
            opus_bitrate: 96_000,
            opus_fec: true,
            opus_dtx: true,
            opus_stereo: false,
            media_limits_management: true,
        },
    )
    .await
    .expect("set server config");
    assert_eq!(applied_cfg.max_clients, 100);

    join_channel_acknowledged(
        &cm,
        JoinChannel {
            channel_id: 5,
            ..Default::default()
        },
    )
    .await
    .expect("join ack");
    move_client_acknowledged(
        &cm,
        MoveClient {
            client_id: "target".to_owned(),
            channel_id: 7,
            ..Default::default()
        },
    )
    .await
    .expect("move ack");
    kick_client_acknowledged(
        &cm,
        KickClient {
            client_id: "target".to_owned(),
            ban: true,
            ..Default::default()
        },
    )
    .await
    .expect("ban saved");
    let unconfirmed_err = kick_client_acknowledged(
        &cm,
        KickClient {
            client_id: "target".to_owned(),
            ban: true,
            ..Default::default()
        },
    )
    .await
    .unwrap_err();
    assert!(unconfirmed_err.contains("ban persistence is unconfirmed"));

    srv_task.await.unwrap();
}

// --- 8. Media Control, Roster, Limits, Relay, Spoken Names, Positional, Stream Diag ---

#[tokio::test]
async fn media_control_roster_limits_relay_spoken_names_positional_and_stream_diag() {
    let sink = RecordingSink::new();
    let cm = ConnManager::new(ConnConfig {
        sink: Some(sink.clone()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (epoch, mut server) = attach_duplex(&cm);
    cm.configure_session_for_test(
        "srv:9987",
        "self",
        "me",
        "dev-self",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities {
            audio_state: true,
            voice_telemetry: true,
            stream_video_quality: true,
            stream_diagnostics: true,
            stream_source_quality: true,
            stream_codec: true,
            stream_hevc: true,
            stream_codec_refresh: true,
            stream_receiver_recovery: true,
            spoken_names: true,
            managed_relay: true,
            ..Default::default()
        },
    );

    // Capability gates
    assert!(supports_stream_diagnostics(&cm));
    assert!(supports_stream_video_quality(&cm));
    assert!(supports_stream_source_quality(&cm));
    assert!(supports_stream_codec(&cm));
    assert!(supports_stream_hevc(&cm));
    assert!(supports_stream_codec_refresh(&cm));
    assert!(supports_stream_receiver_recovery(&cm));
    assert!(valid_client_hevc_level(120));
    assert!(!valid_client_hevc_level(99));
    assert!(valid_client_video_codecs(
        &["vp8".to_owned(), "h265".to_owned()],
        120,
        true
    ));
    assert!(!valid_client_video_codecs(&["h264".to_owned()], 0, true));

    // Media control reply validation (missing/null/wrong rejected)
    let want_mc = MediaControlSaved {
        operation: MSG_WHISPER_SET,
        client_id: "self".to_owned(),
        active: false,
        max_height: 0,
        quality: String::new(),
        unique_ids: vec!["peer".to_owned()],
        channel_ids: vec![3],
        ..Default::default()
    };
    let good_frame = encode(MSG_MEDIA_CONTROL_SAVED, &want_mc).unwrap();
    validate_media_control_reply(&good_frame, &want_mc).expect("valid reply");
    let old_server = Frame::new(
        MSG_MEDIA_CONTROL_SAVED.raw(),
        br#"{"operation":21,"client_id":"self","active":false,"max_height":0,"quality":"","unique_ids":null,"channel_ids":null}"#.to_vec(),
    );
    let without_lists = MediaControlSaved {
        unique_ids: Vec::new(),
        channel_ids: Vec::new(),
        ..want_mc.clone()
    };
    validate_media_control_reply(&old_server, &without_lists).expect("null lists");
    let bad_frame = Frame::new(
        MSG_MEDIA_CONTROL_SAVED.raw(),
        br#"{"operation":21,"client_id":"self","active":null,"max_height":0,"quality":"","unique_ids":["peer"],"channel_ids":[3]}"#.to_vec(),
    );
    assert!(validate_media_control_reply(&bad_frame, &want_mc).is_err());

    // Media limits decode & auth check
    let limits_frame = encode(
        MSG_MEDIA_LIMITS_CHANGED,
        &MediaLimitsChanged {
            revision: 3,
            limits: MediaLimits {
                video_max_bitrate: 8_000_000,
                video_max_width: 2560,
                video_max_height: 1440,
            },
        },
    )
    .unwrap();
    let decoded_limits = decode_media_limits_changed(&limits_frame).expect("decode limits");
    assert_eq!(decoded_limits.revision, 3);
    cm.dispatch_from(epoch, limits_frame).await;
    assert_eq!(get_media_limits(&cm).video_max_bitrate, 8_000_000);
    assert_eq!(sink.count("media_limits_changed"), 1);

    let auth_with_limits = Frame::new(
        MSG_AUTH_RESPONSE.raw(),
        br#"{"ok":true,"media_limits":{"video_max_bitrate":1000,"video_max_width":640,"video_max_height":480}}"#.to_vec(),
    );
    assert!(has_complete_auth_media_limits(&auth_with_limits));
    let auth_missing_limits = Frame::new(
        MSG_AUTH_RESPONSE.raw(),
        br#"{"ok":true,"media_limits":{"video_max_bitrate":1000,"video_max_width":null,"video_max_height":480}}"#.to_vec(),
    );
    assert!(!has_complete_auth_media_limits(&auth_missing_limits));

    // Media roster snapshot + incremental events + channel-media target checking
    let mut roster = MediaRoster::new();
    roster.note_snapshot(
        br#"{
            "root_channels": [{
                "clients": [
                    {"client_id":"self","unique_id":"me","channel_id":5,"media_device":"dev-self"},
                    {"client_id":"c-bob","unique_id":"bob","channel_id":5,"media_device":"dev-bob"},
                    {"client_id":"c-inv","unique_id":"inv","channel_id":5,"media_device":"dev-inv","status":"invisible"}
                ]
            }]
        }"#,
    );
    let mk_req = |principal: &str, device: &str, ch: &str| MediaKeyRequest {
        principal: principal.to_owned(),
        device: device.to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: MediaControlScope {
            scope_type: "channel-media".to_owned(),
            id: ch.to_owned(),
        },
        epoch: 1,
        expires_at: 999,
        logical_id: String::new(),
        data: b"{}".to_vec(),
    };
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &mk_req("bob", "dev-bob", "5"))
            .is_ok()
    );
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &mk_req("inv", "dev-inv", "5"))
            .is_err()
    );
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &mk_req("me", "dev-self", "5"))
            .is_err()
    );
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &mk_req("bob", "dev-bob", "05"))
            .is_err()
    );
    roster.note_event(r#"{"type":"user_moved","data":{"client_id":"c-bob","channel_id":6}}"#);
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &mk_req("bob", "dev-bob", "5"))
            .is_err()
    );
    roster.note_event(r#"{"type":"user_left","data":{"client_id":"c-bob"}}"#);
    roster.note_event(
        r#"{"type":"user_joined","data":{"client_id":"c-new","unique_id":"new","channel_id":5}}"#,
    );
    roster.note_event(
        r#"{"type":"media_device_changed","data":{"client_id":"c-new","media_device":"dev-new"}}"#,
    );
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &mk_req("new", "dev-new", "5"))
            .is_ok()
    );

    // Stream diagnostic exporter
    let exp_dir = temp_dir("stream-export");
    let exporter = StreamDiagnosticExporter::new();
    let dest = exp_dir.join("diag.json");
    assert_eq!(
        exporter.save_with(r#"{"ok":true}"#, || Ok(Some(dest.clone()))),
        SaveDiagnosticOutcome::Saved
    );
    assert_eq!(fs::read_to_string(&dest).unwrap(), r#"{"ok":true}"#);
    assert_eq!(
        save_stream_diagnostics("not json", || Ok(Some(dest.clone())), |_, _| Ok(())),
        SaveDiagnosticOutcome::Error
    );
    assert_eq!(
        save_stream_diagnostics("[1,2]", || Ok(Some(dest.clone())), |_, _| Ok(())),
        SaveDiagnosticOutcome::Error
    );
    assert_eq!(
        save_stream_diagnostics(r#"{"ok":true}"#, || Ok(None), |_, _| Ok(())),
        SaveDiagnosticOutcome::Cancelled
    );

    // Positional audio local file validation
    let settings_file = exp_dir.join("settings.json");
    let pos_path = positional_input_path(&settings_file).unwrap();
    fs::create_dir_all(pos_path.parent().unwrap()).unwrap();
    let valid_pos = PositionalInput {
        channel_id: 5,
        context: "game".to_owned(),
        x: 1.0,
        y: 2.0,
        z: 3.0,
        forward: [0.0, 0.0, 1.0],
        up: [0.0, 1.0, 0.0],
    };
    fs::write(&pos_path, serde_json::to_vec(&valid_pos).unwrap()).unwrap();
    assert_eq!(
        read_positional_input(true, &settings_file).expect("valid positional"),
        valid_pos
    );
    assert!(read_positional_input(false, &settings_file).is_err());
    let bad_orient = PositionalInput {
        forward: [1.0, 0.0, 0.0],
        up: [1.0, 0.0, 0.0], // parallel, not orthogonal!
        ..valid_pos.clone()
    };
    fs::write(&pos_path, serde_json::to_vec(&bad_orient).unwrap()).unwrap();
    assert!(read_positional_input(true, &settings_file).is_err());

    // Drive wire roundtrips for audio_state, voice_queue, video_stream, stream_diagnostics,
    // stream_video_quality, media_control, set_media_limits, relay, spoken_names, voice_diagnostics,
    // positional, webrtc answer + ice candidate.
    let srv = tokio::spawn(async move {
        // 1. AudioStateSet (deafened=true coerces muted=true)
        let f = read_frame_async(&mut server).await.unwrap();
        let req = decode::<AudioStateSet>(Some(&f)).unwrap();
        assert!(req.muted && req.deafened);
        write_frame_async(
            &mut server,
            &encode(
                MSG_AUDIO_STATE_SAVED,
                &AudioStateSaved {
                    client_id: "self".to_owned(),
                    muted: true,
                    deafened: true,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 2. VoiceQueue
        let f = read_frame_async(&mut server).await.unwrap();
        let vq = decode::<VoiceQueueRequest>(Some(&f)).unwrap();
        write_frame_async(
            &mut server,
            &encode(
                MSG_VOICE_QUEUE_RESULT,
                &VoiceQueueResult {
                    channel_id: vq.channel_id,
                    action: vq.action,
                    client_id: "self".to_owned(),
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 3. VideoStreamControl (publish source h265)
        let f = read_frame_async(&mut server).await.unwrap();
        let vsc = decode::<VideoStreamControl>(Some(&f)).unwrap();
        assert_eq!(vsc.publisher_id, "self");
        write_frame_async(
            &mut server,
            &encode(
                MSG_VIDEO_STREAM_RESULT,
                &VideoStreamResult {
                    action: vsc.action,
                    publisher_id: "self".to_owned(),
                    slot: "screen".to_owned(),
                    generation: 42,
                    revision: 1,
                    session: 7,
                    active: true,
                    streams: vec![VideoStream {
                        publisher_id: "self".to_owned(),
                        slot: "screen".to_owned(),
                        generation: 42,
                        quality_mode: "source".to_owned(),
                        codec: "h265".to_owned(),
                        hevc_level_id: 120,
                        codec_revision: 1,
                        upload_active: Some(true),
                        ..Default::default()
                    }],
                    quality_mode: "source".to_owned(),
                    codec: "h265".to_owned(),
                    hevc_level_id: 120,
                    codec_revision: 1,
                    upload_active: Some(true),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 4. StreamDiagnostics (preserves uint64 > 2^53)
        let f = read_frame_async(&mut server).await.unwrap();
        let sd = decode::<VideoStreamControl>(Some(&f)).unwrap();
        assert_eq!(sd.generation, 9_007_199_254_740_993);
        write_frame_async(
            &mut server,
            &encode(
                MSG_VIDEO_STREAM_RESULT,
                &VideoStreamResult {
                    action: "diagnostics".to_owned(),
                    publisher_id: sd.publisher_id.clone(),
                    slot: sd.slot.clone(),
                    generation: sd.generation,
                    session: sd.session,
                    diagnostics: Some(VideoStreamDiagnostics {
                        publisher_id: sd.publisher_id,
                        slot: sd.slot,
                        generation: sd.generation,
                        session: sd.session,
                        sender_report: Some(noxa_netproto::VideoSenderReport {
                            rows: vec![VideoSenderDiagnostics {
                                ssrc: 1234,
                                slot: "screen".to_owned(),
                                generation: 9_007_199_254_740_993,
                                ..Default::default()
                            }],
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 5. Per-stream VideoQuality (server sends non-null empty arrays [] for unique_ids/channel_ids)
        let f = read_frame_async(&mut server).await.unwrap();
        assert_eq!(MessageType(f.msg_type), MSG_VIDEO_QUALITY);
        let reply_vq = json!({
            "operation": MSG_VIDEO_QUALITY.raw(),
            "client_id": "self",
            "active": false,
            "max_height": 0,
            "quality": "high",
            "unique_ids": [],
            "channel_ids": [],
            "publisher_id": "pub",
            "slot": "screen",
            "generation": "99",
            "session": "4"
        });
        write_frame_async(
            &mut server,
            &Frame::new(
                MSG_MEDIA_CONTROL_SAVED.raw(),
                serde_json::to_vec(&reply_vq).unwrap(),
            ),
        )
        .await
        .unwrap();

        // 6. Media control tabs (PrioritySpeaker, WhisperSet, ScreenShare, VideoQuality)
        for expected_op in [
            MSG_PRIORITY_SPEAKER,
            MSG_WHISPER_SET,
            MSG_SCREEN_SHARE,
            MSG_VIDEO_QUALITY,
        ] {
            let f = read_frame_async(&mut server).await.unwrap();
            assert_eq!(MessageType(f.msg_type), expected_op);
            let reply = match expected_op {
                MSG_PRIORITY_SPEAKER => json!({
                    "operation": MSG_PRIORITY_SPEAKER.raw(),
                    "client_id": "self",
                    "active": true,
                    "max_height": 0,
                    "quality": "",
                    "unique_ids": [],
                    "channel_ids": []
                }),
                MSG_WHISPER_SET => json!({
                    "operation": MSG_WHISPER_SET.raw(),
                    "client_id": "self",
                    "active": true,
                    "max_height": 0,
                    "quality": "",
                    "unique_ids": ["u2"],
                    "channel_ids": [5]
                }),
                MSG_SCREEN_SHARE => json!({
                    "operation": MSG_SCREEN_SHARE.raw(),
                    "client_id": "self",
                    "active": true,
                    "max_height": 1080,
                    "quality": "",
                    "unique_ids": [],
                    "channel_ids": []
                }),
                _ => json!({
                    "operation": MSG_VIDEO_QUALITY.raw(),
                    "client_id": "self",
                    "active": false,
                    "max_height": 0,
                    "quality": "mid",
                    "unique_ids": [],
                    "channel_ids": []
                }),
            };
            write_frame_async(
                &mut server,
                &Frame::new(
                    MSG_MEDIA_CONTROL_SAVED.raw(),
                    serde_json::to_vec(&reply).unwrap(),
                ),
            )
            .await
            .unwrap();
        }

        // 7. SetMediaLimits
        let f = read_frame_async(&mut server).await.unwrap();
        assert_eq!(MessageType(f.msg_type), MSG_MEDIA_LIMITS_SET);
        write_frame_async(
            &mut server,
            &encode(
                MSG_MEDIA_LIMITS_SAVED,
                &MediaLimitsSaved {
                    revision: 4,
                    limits: MediaLimits {
                        video_max_bitrate: 6_000_000,
                        video_max_width: 1920,
                        video_max_height: 1080,
                    },
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 8. Relay refresh + revoke
        let f = read_frame_async(&mut server).await.unwrap();
        let rr = decode::<RelayRequest>(Some(&f)).unwrap();
        assert_eq!(rr.action, "refresh");
        write_frame_async(
            &mut server,
            &encode(
                MSG_RELAY_RESPONSE,
                &RelayResponse {
                    action: "refresh".to_owned(),
                    session_id: "self".to_owned(),
                    generation: 2,
                    server_time: 10_000,
                    issued_at: 10_000,
                    refresh_at: 20_000,
                    expires_at: 60_000,
                    ice_servers: vec![IceServer {
                        urls: vec!["turns:relay.example:443".to_owned()],
                        username: "u".to_owned(),
                        credential: "secret-turn".to_owned(),
                    }],
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        let f = read_frame_async(&mut server).await.unwrap();
        let rr2 = decode::<RelayRequest>(Some(&f)).unwrap();
        assert_eq!(rr2.action, "revoke");
        write_frame_async(
            &mut server,
            &encode(
                MSG_RELAY_RESPONSE,
                &RelayResponse {
                    action: "revoke".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();

        // 9. SpokenNameGet (ready WAV + pending)
        for pending in [false, true] {
            let f = read_frame_async(&mut server).await.unwrap();
            let req = decode::<SpokenNameGet>(Some(&f)).unwrap();
            let wav = b"RIFF\x24\x00\x00\x00WAVEfmt ";
            let resp = SpokenNameData {
                client_id: req.client_id,
                language: req.language,
                nickname: "Alice".to_owned(),
                key: "a".repeat(64),
                data_base64: if pending {
                    String::new()
                } else {
                    BASE64_STD.encode(wav)
                },
                pending,
            };
            write_frame_async(&mut server, &encode(MSG_SPOKEN_NAME_DATA, &resp).unwrap())
                .await
                .unwrap();
        }

        // 10. VoiceTelemetry + PositionUpdate + WebRTCAnswer + IceCandidate
        let f_vt = read_frame_async(&mut server).await.unwrap();
        assert_eq!(MessageType(f_vt.msg_type), MSG_VOICE_TELEMETRY);
        let f_pos = read_frame_async(&mut server).await.unwrap();
        assert_eq!(MessageType(f_pos.msg_type), MSG_POSITION_UPDATE);
        let _ = read_frame_async(&mut server).await.unwrap(); // answer
        let _ = read_frame_async(&mut server).await.unwrap(); // candidate
    });

    set_audio_state(&cm, false, true)
        .await
        .expect("audio state");
    let vqr = voice_queue(
        &cm,
        VoiceQueueRequest {
            action: "raise".to_owned(),
            channel_id: 5,
            client_id: String::new(),
        },
    )
    .await
    .expect("voice queue");
    assert_eq!(vqr.channel_id, 5);

    let vsr = video_stream_control(
        &cm,
        VideoStreamControl {
            action: "publish".to_owned(),
            slot: "screen".to_owned(),
            revision: 1,
            session: 7,
            active: true,
            quality_mode: "source".to_owned(),
            codecs: vec!["vp8".to_owned(), "h265".to_owned()],
            hevc_level_id: 120,
            codec_revision: 1,
            ..Default::default()
        },
    )
    .await
    .expect("video stream control");
    assert_eq!(vsr.generation, 42);
    assert_eq!(vsr.codec, "h265");

    let diag = stream_diagnostics(&cm, "pub", "screen", "9007199254740993", "2")
        .await
        .expect("stream diagnostics");
    assert_eq!(diag.generation, 9_007_199_254_740_993);
    assert!(is_stream_diagnostics_read(
        MSG_VIDEO_STREAM_CONTROL,
        br#"{"action":"diagnostics"}"#
    ));

    set_stream_video_quality(&cm, "pub", "screen", "99", "4", "high")
        .await
        .expect("stream quality");
    set_priority_speaker(&cm, true).await.expect("priority");
    whisper_set(&cm, vec!["u2".to_owned()], vec![5], true)
        .await
        .expect("whisper");
    set_screen_share_quality(&cm, true, 1080)
        .await
        .expect("screen share");
    set_video_quality(&cm, "mid").await.expect("video quality");

    let saved_limits = set_media_limits(
        &cm,
        MediaLimits {
            video_max_bitrate: 6_000_000,
            video_max_width: 1920,
            video_max_height: 1080,
        },
    )
    .await
    .expect("set media limits");
    assert_eq!(saved_limits.revision, 4);

    let lease = get_relay_lease(&cm).await.expect("relay lease");
    assert_eq!(lease.generation, 2);
    assert!(lease.ice_servers.is_empty()); // stripped from lease getter
    let ice = get_ice_servers(&cm).await;
    assert_eq!(ice.len(), 1);
    assert_eq!(ice[0].credential, "secret-turn");
    assert_eq!(sink.count("relay_changed"), 1);
    // Second refresh_relay before deadline is a no-op.
    refresh_relay(&cm, epoch).await.expect("not due");
    revoke_relay(&cm, "self", false).await.expect("revoke");

    assert!(get_spoken_name(&cm, "c2", "fr").await.is_err());
    let sn = get_spoken_name(&cm, "c2", "en").await.expect("spoken name");
    assert!(!sn.pending && sn.nickname == "Alice");
    let sn_pending = get_spoken_name(&cm, "c2", "de")
        .await
        .expect("spoken pending");
    assert!(sn_pending.pending && sn_pending.data_base64.is_empty());

    report_voice_diagnostics(
        &cm,
        VoiceTelemetry {
            session_id: "sess-1".to_owned(),
            channel_id: 5,
            connection_state: "connected".to_owned(),
            output_state: "running".to_owned(),
            volume: 100,
            tracks: vec![VoiceReceiverDiagnostics {
                track_id: "t1".to_owned(),
                ..Default::default()
            }],
            ..Default::default()
        },
        "0.7.1",
    )
    .await
    .expect("voice telemetry");
    publish_position(&cm, true, valid_pos.position_update())
        .await
        .expect("position");
    send_webrtc_answer(&cm, "v=0").await.expect("answer");
    send_ice_candidate(&cm, "candidate:1", "0", 0)
        .await
        .expect("ice");

    srv.await.unwrap();
    let _ = fs::remove_dir_all(&exp_dir);
}

// --- 9. Private Calls: Crypto Authentication, Validation, Key Binding, Pacing ---

struct MockCallResolver {
    peers: HashMap<String, [u8; 32]>,
    devices: HashMap<String, Vec<DmTrustedDevice>>,
}

impl CallPeerKeyResolver for MockCallResolver {
    fn peer_pub_key(&self, uid: &str) -> Option<[u8; 32]> {
        self.peers.get(uid).copied()
    }

    fn verify_own_key(
        &self,
        uid: &str,
        encoded: &str,
        _own_pub: &[u8; 32],
    ) -> Result<[u8; 32], String> {
        let rec = noxa_e2ee::parse_key_record(encoded, uid).map_err(|e| e.to_string())?;
        let arr: [u8; 32] = rec
            .encryption_key
            .try_into()
            .map_err(|_| "bad len".to_owned())?;
        Ok(arr)
    }

    fn verify_peer_record(&self, uid: &str, encoded: &str) -> Result<[u8; 32], String> {
        let rec = noxa_e2ee::parse_key_record(encoded, uid).map_err(|e| e.to_string())?;
        let arr: [u8; 32] = rec
            .encryption_key
            .try_into()
            .map_err(|_| "bad len".to_owned())?;
        Ok(arr)
    }

    fn dm_device_list(
        &self,
        uid: &str,
        _force_refresh: bool,
    ) -> Result<Vec<DmTrustedDevice>, String> {
        Ok(self.devices.get(uid).cloned().unwrap_or_default())
    }
}

#[tokio::test]
async fn private_calls_authentication_subconnections_key_binding_and_stop() {
    // 1. Pure description crypto & substitution checks
    let alice = Identity::generate("Alice").unwrap();
    let bob = Identity::generate("Bob").unwrap();
    let (a_pub, a_priv) = alice.x25519().unwrap();
    let (b_pub, b_priv) = bob.x25519().unwrap();

    let desc = PrivateCallDescription {
        call_id: "call-1".to_owned(),
        from: "alice".to_owned(),
        to: "bob".to_owned(),
        kind: "offer".to_owned(),
        sdp: "v=0\r\na=fingerprint:sha-256 01:02\r\n".to_owned(),
        sub: String::new(),
        features: CALL_FEATURES.iter().map(|s| (*s).to_owned()).collect(),
    };
    let sealed = seal_dm(&serde_json::to_string(&desc).unwrap(), &b_pub, &a_priv).unwrap();
    let sig = CallSignal {
        call_id: "call-1".to_owned(),
        from: "alice".to_owned(),
        to: "bob".to_owned(),
        body: sealed,
    };
    let opened = open_private_call_description(&sig, "bob", &a_pub, &b_priv).expect("open");
    assert_eq!(opened.features, vec![CALL_FEATURE_SCREEN_SUB]);

    // Substituted routing fails
    let mut bad_sig = sig.clone();
    bad_sig.call_id = "other".to_owned();
    assert!(open_private_call_description(&bad_sig, "bob", &a_pub, &b_priv).is_err());

    // Sub-connection shape & candidates bounds
    assert!(valid_call_description_shape(&PrivateCallDescription {
        kind: "offer".to_owned(),
        sub: CALL_SUB_SCREEN.to_owned(),
        ..Default::default()
    }));
    assert!(!valid_call_description_shape(&PrivateCallDescription {
        kind: "answer".to_owned(),
        sub: CALL_SUB_SCREEN.to_owned(),
        ..Default::default()
    }));
    assert!(valid_call_description_shape(&PrivateCallDescription {
        kind: "answer".to_owned(),
        sub: CALL_SUB_SCREEN_REPLY.to_owned(),
        ..Default::default()
    }));
    let valid_cand = r#"[{"candidate":"candidate:1 1 udp 1 127.0.0.1 9999 typ host","sdpMid":"0","sdpMLineIndex":0}]"#;
    assert!(valid_private_call_payload("candidates", valid_cand));
    assert!(!valid_private_call_payload("candidates", "[]"));
    assert!(!valid_private_call_payload("candidates", "[null]"));
    assert!(!valid_private_call_payload(
        "candidates",
        r#"[{"candidate":"candidate:1","sdpMLineIndex":-1}]"#
    ));

    // Participant visibility across own sessions
    assert!(call_participant_visible(
        &CallParticipant {
            client_id: "mine".to_owned(),
            state: "accepted".to_owned(),
            ..Default::default()
        },
        "mine"
    ));
    assert!(call_participant_visible(
        &CallParticipant {
            client_id: String::new(),
            state: "ringing".to_owned(),
            ..Default::default()
        },
        "mine"
    ));
    assert!(call_participant_visible(
        &CallParticipant {
            client_id: "phone".to_owned(),
            state: CALL_STATE_ELSEWHERE.to_owned(),
            ..Default::default()
        },
        "mine"
    ));
    assert!(!call_participant_visible(
        &CallParticipant {
            client_id: "phone".to_owned(),
            state: "accepted".to_owned(),
            ..Default::default()
        },
        "mine"
    ));
    assert!(is_private_call_read(
        MSG_CALL_REQUEST,
        br#"{"action":"history"}"#
    ));

    // 2. End-to-end bound send + open + stop over duplex transport
    let a_uid = alice.unique_id().unwrap();
    let b_uid = bob.unique_id().unwrap();
    let a_rec = signed_e2e_key_record(&alice, &a_uid).unwrap();
    let b_rec = signed_e2e_key_record(&bob, &b_uid).unwrap();

    let cm = ConnManager::new(ConnConfig {
        identity: Some(alice.clone()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, mut server) = attach_duplex(&cm);
    cm.configure_session_for_test(
        "srv:9987",
        "mine",
        &a_uid,
        "dev-a",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
    );

    // Raw PrivateCallForTab must refuse action == "signal".
    assert!(
        private_call(
            &cm,
            CallRequest {
                action: "signal".to_owned(),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );

    let (sig_tx, mut sig_rx) = mpsc::channel::<String>(4);
    let call_snapshot = CallSession {
        id: "call-42".to_owned(),
        caller: a_uid.clone(),
        revision: 2,
        key_binding: true,
        participants: vec![
            CallParticipant {
                unique_id: a_uid.clone(),
                client_id: "mine".to_owned(),
                state: "accepted".to_owned(),
                public_key: a_rec,
                device_id: "dev-a".to_owned(),
            },
            CallParticipant {
                unique_id: b_uid.clone(),
                client_id: "peer-c".to_owned(),
                state: "accepted".to_owned(),
                public_key: b_rec,
                device_id: "dev-b".to_owned(),
            },
        ],
        ..Default::default()
    };

    let srv_call = call_snapshot.clone();
    let srv = tokio::spawn(async move {
        // Handle: send(get + signal), screen_reply(get + signal), open(get), stop(get + leave)
        for _ in 0..7 {
            let f = read_frame_async(&mut server).await.unwrap();
            let req = decode::<CallRequest>(Some(&f)).unwrap();
            if req.action == "signal" {
                let _ = sig_tx.send(req.signal.clone()).await;
            }
            write_frame_async(
                &mut server,
                &encode(
                    MSG_CALL_RESULT,
                    &CallResult {
                        action: req.action,
                        call: Some(srv_call.clone()),
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        }
        server
    });

    let resolver = MockCallResolver {
        peers: HashMap::new(),
        devices: HashMap::new(),
    };
    let peer = Arc::new(());
    send_private_call_description(
        &cm,
        cm.current_epoch(),
        &resolver,
        "call-42",
        &b_uid,
        "",
        "offer",
        "v=0\r\na=fingerprint:sha-256 01:02\r\n",
        &Arc::downgrade(&peer),
    )
    .await
    .expect("send offer");
    let sent_offer = sig_rx.recv().await.unwrap();
    let dec_offer = open_dm(&sent_offer, &a_pub, &b_priv).expect("bob opens offer");
    assert!(dec_offer.contains(CALL_FEATURE_SCREEN_SUB));

    send_private_call_screen_reply(
        &cm,
        cm.current_epoch(),
        &resolver,
        "call-42",
        &b_uid,
        "answer",
        "v=0\r\na=fingerprint:sha-256 03:04\r\n",
        &Arc::downgrade(&peer),
    )
    .await
    .expect("send screen reply");
    let sent_sub = sig_rx.recv().await.unwrap();
    let dec_sub = open_dm(&sent_sub, &a_pub, &b_priv).expect("bob opens screen reply");
    let parsed_sub: PrivateCallDescription = serde_json::from_str(&dec_sub).unwrap();
    assert_eq!(parsed_sub.sub, CALL_SUB_SCREEN_REPLY);

    let bob_ans = PrivateCallDescription {
        call_id: "call-42".to_owned(),
        from: b_uid.clone(),
        to: a_uid.clone(),
        kind: "answer".to_owned(),
        sdp: "v=0\r\na=fingerprint:sha-256 05:06\r\n".to_owned(),
        ..Default::default()
    };
    let bob_body = seal_dm(&serde_json::to_string(&bob_ans).unwrap(), &a_pub, &b_priv).unwrap();
    let got_ans = open_private_call_description_for_conn(
        &cm,
        cm.current_epoch(),
        &resolver,
        &CallSignal {
            call_id: "call-42".to_owned(),
            from: b_uid,
            to: a_uid,
            body: bob_body,
        },
    )
    .await
    .expect("open bob answer");
    assert_eq!(got_ans.kind, "answer");

    stop_private_call(&cm, "call-42").await.expect("stop call");
    let mut server = srv.await.unwrap();

    // The call connection ends while its description waits for the answer to
    // another call request: the description is never sent.
    let read = async |server: &mut DuplexStream| {
        let frame = read_frame_async(server).await.unwrap();
        decode::<CallRequest>(Some(&frame)).unwrap()
    };
    let answer = |action: &str| {
        let result = CallResult {
            action: action.to_owned(),
            call: Some(call_snapshot.clone()),
            ..Default::default()
        };
        encode(MSG_CALL_RESULT, &result).unwrap()
    };
    let (epoch, ended) = (cm.current_epoch(), Arc::downgrade(&peer));
    let get = || CallRequest {
        action: "get".to_owned(),
        id: "call-42".to_owned(),
        ..Default::default()
    };
    let description = send_private_call_description(
        &cm,
        epoch,
        &resolver,
        "call-42",
        &call_snapshot.participants[1].unique_id,
        "",
        "offer",
        "v=0\r\na=fingerprint:sha-256 01:02\r\n",
        &ended,
    );
    let other = async {
        // Asks after the description, so its answer comes second.
        tokio::task::yield_now().await;
        private_call(&cm, get()).await
    };
    let server_side = async {
        assert_eq!(read(&mut server).await.action, "get");
        write_frame_async(&mut server, &answer("get"))
            .await
            .unwrap();
        assert_eq!(read(&mut server).await.action, "get");
        // By now the description waits behind this one.
        tokio::time::sleep(Duration::from_millis(300)).await;
        drop(peer);
        write_frame_async(&mut server, &answer("get"))
            .await
            .unwrap();
        let next = tokio::time::timeout(Duration::from_millis(300), read(&mut server));
        assert!(next.await.is_err(), "it was sent all the same");
    };
    let (sent, other, ()) = tokio::join!(description, other, server_side);
    assert!(sent.unwrap_err().contains("closed"));
    other.expect("the other request");

    // Ensure json! macro stays used/clean
    let _ = json!({"ok": true});
}

// --- 13. Pre-merge Review Regression Tests ---

#[tokio::test]
async fn atomic_session_install_before_reader_start_no_race() {
    let dir = temp_dir("atomic-install");
    let (acceptor, _fp) = spawn_tls_server_cert(&dir);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();

    let (pong_tx, pong_rx) = tokio::sync::oneshot::channel();
    let srv = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let _auth = read_frame_async(&mut tls).await.unwrap();
        let resp = AuthResponse {
            ok: true,
            client_id: "c-atomic".to_owned(),
            unique_id: "u-atomic".to_owned(),
            authorization_model: AUTHORIZATION_MODEL_ROLES_V1.to_owned(),
            capabilities: vec![CAPABILITY_FAST_HEARTBEAT.to_owned()],
            media_limits: Some(MediaLimits {
                video_max_bitrate: 4_000_000,
                video_max_width: 1920,
                video_max_height: 1080,
            }),
            media_limits_revision: 10,
            ..Default::default()
        };
        write_frame_async(&mut tls, &encode(MSG_AUTH_RESPONSE, &resp).unwrap())
            .await
            .unwrap();
        let _kp = read_frame_async(&mut tls).await.unwrap();
        // Immediately push an older media-limits revision (5 <= 10) right after KeyPublish.
        // Because session state is populated atomically BEFORE the reader spawns, rev 5 MUST be ignored.
        write_frame_async(
            &mut tls,
            &encode(
                MSG_MEDIA_LIMITS_CHANGED,
                &MediaLimitsChanged {
                    limits: MediaLimits {
                        video_max_bitrate: 500_000,
                        video_max_width: 640,
                        video_max_height: 360,
                    },
                    revision: 5,
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
        // Barrier ping so we know reader processed the frame.
        write_frame_async(&mut tls, &encode(MSG_PING, &Ping).unwrap())
            .await
            .unwrap();
        let pong = read_frame_async(&mut tls).await.unwrap();
        assert_eq!(MessageType(pong.msg_type), MSG_PONG);
        let _ = pong_tx.send(());
        let _ = read_frame_async(&mut tls).await;
    });

    let sink = RecordingSink::new();
    let cm = ConnManager::new(ConnConfig {
        sink: Some(sink.clone()),
        identity: Some(Identity::generate("Atomic").unwrap()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    cm.connect_named(ConnectCredentials {
        addr,
        nickname: "Atomic".to_owned(),
        ..Default::default()
    })
    .await
    .expect("connect");

    tokio::time::timeout(Duration::from_secs(5), pong_rx)
        .await
        .expect("barrier pong timeout")
        .expect("barrier pong");
    assert_eq!(cm.media_limits_snapshot().video_max_bitrate, 4_000_000);
    assert_eq!(sink.count("media_limits_changed"), 0);
    cm.disconnect().await;
    srv.await.unwrap();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn deliberate_disconnect_does_not_emit_disconnected_when_peer_closes_on_goodbye() {
    let sink = RecordingSink::new();
    let cm = ConnManager::new(ConnConfig {
        sink: Some(sink.clone()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, mut server) = attach_duplex(&cm);
    let srv = tokio::spawn(async move {
        let f = read_frame_async(&mut server).await.unwrap();
        assert_eq!(MessageType(f.msg_type), MSG_GOODBYE);
        // Immediately close socket upon receiving Goodbye.
        drop(server);
    });

    cm.disconnect().await;
    srv.await.unwrap();
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!cm.connected());
    assert_eq!(sink.count("disconnected"), 0);
}

#[tokio::test]
async fn request_future_cancellation_drains_read_and_terminates_mutation() {
    // Part A: cancelling a drainable request abandons & drains it without closing the connection.
    let sink_a = RecordingSink::new();
    let cm_a = ConnManager::new(ConnConfig {
        sink: Some(sink_a.clone()),
        heartbeat_interval: Duration::ZERO,
        request_drain_timeout: Duration::from_secs(2),
        ..Default::default()
    });
    let (_ep_a, mut server_a) = attach_duplex(&cm_a);

    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    let (release_late_tx, release_late_rx) = tokio::sync::oneshot::channel();
    let (drained_tx, drained_rx) = tokio::sync::oneshot::channel();
    let srv_a = tokio::spawn(async move {
        let f1 = read_frame_async(&mut server_a).await.unwrap();
        assert_eq!(MessageType(f1.msg_type), MSG_AVATAR_GET);
        let _ = seen_tx.send(());
        // Wait until caller verified PendingRequestExists, then send late reply + barrier.
        let _ = release_late_rx.await;
        write_frame_async(
            &mut server_a,
            &encode(
                MSG_AVATAR_DATA,
                &AvatarData {
                    unique_id: "late".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
        write_frame_async(&mut server_a, &encode(MSG_PING, &Ping).unwrap())
            .await
            .unwrap();
        let pong = read_frame_async(&mut server_a).await.unwrap();
        assert_eq!(MessageType(pong.msg_type), MSG_PONG);
        let _ = drained_tx.send(());

        let f2 = read_frame_async(&mut server_a).await.unwrap();
        assert_eq!(MessageType(f2.msg_type), MSG_AVATAR_GET);
        write_frame_async(
            &mut server_a,
            &encode(
                MSG_AVATAR_DATA,
                &AvatarData {
                    unique_id: "fresh".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap(),
        )
        .await
        .unwrap();
    });

    {
        let avatar_req = AvatarGet::default();
        let mut req_fut = Box::pin(cm_a.request(
            MSG_AVATAR_GET,
            MSG_AVATAR_DATA,
            &avatar_req,
            Duration::from_secs(5),
        ));
        tokio::select! {
            _ = &mut req_fut => panic!("request should still be pending"),
            _ = seen_rx => {}
        }
        // Dropping req_fut here cancels it after the frame was sent!
    }
    assert!(cm_a.connected());
    assert_eq!(sink_a.count("disconnected"), 0);
    // Immediate retry sees abandoned slot still draining.
    let immediate = cm_a
        .request(
            MSG_AVATAR_GET,
            MSG_AVATAR_DATA,
            &AvatarGet::default(),
            Duration::from_millis(50),
        )
        .await;
    assert!(matches!(immediate, Err(ConnError::PendingRequestExists(_))));

    // Release server to send late reply + barrier, then subsequent request succeeds.
    let _ = release_late_tx.send(());
    tokio::time::timeout(Duration::from_secs(5), drained_rx)
        .await
        .expect("drain barrier timeout")
        .expect("drain barrier");
    let fresh = cm_a
        .request(
            MSG_AVATAR_GET,
            MSG_AVATAR_DATA,
            &AvatarGet::default(),
            Duration::from_secs(2),
        )
        .await
        .expect("fresh avatar request after cancelled drain");
    assert_eq!(
        decode::<AvatarData>(Some(&fresh)).unwrap().unique_id,
        "fresh"
    );
    srv_a.await.unwrap();
    cm_a.disconnect().await;

    // Part B: cancelling a non-drainable mutation terminates the epoch immediately.
    let sink_b = RecordingSink::new();
    let cm_b = ConnManager::new(ConnConfig {
        sink: Some(sink_b.clone()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep_b, mut server_b) = attach_duplex(&cm_b);
    let (mut_seen_tx, mut_seen_rx) = tokio::sync::oneshot::channel();
    let srv_b = tokio::spawn(async move {
        let f = read_frame_async(&mut server_b).await.unwrap();
        assert_eq!(MessageType(f.msg_type), MSG_SERVER_CONFIG_SET);
        let _ = mut_seen_tx.send(());
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    {
        let cfg_req = ServerConfig::default();
        let mut req_fut = Box::pin(cm_b.request(
            MSG_SERVER_CONFIG_SET,
            MSG_SERVER_CONFIG_RESPONSE,
            &cfg_req,
            Duration::from_secs(5),
        ));
        tokio::select! {
            _ = &mut req_fut => panic!("mutation should still be pending"),
            _ = mut_seen_rx => {}
        }
        // Drop cancels non-drainable request -> must terminate epoch.
    }
    assert!(!cm_b.connected());
    assert_eq!(sink_b.count("disconnected"), 1);
    srv_b.abort();
}

struct DelayedNonFinalQuicDialer(Duration);

impl QuicDialer for DelayedNonFinalQuicDialer {
    fn dial_quic<'a>(
        &'a self,
        _addr: &'a str,
        _tls_config: rustls::ClientConfig,
        _state: Arc<Mutex<TofuHandshakeState>>,
    ) -> BoxFuture<'a, Result<DialedStream, ConnError>> {
        let delay = self.0;
        Box::pin(async move {
            tokio::time::sleep(delay).await;
            Err(ConnError::Transport("quic unreachable".to_owned()))
        })
    }
}

#[tokio::test]
async fn dial_pinned_quic_fast_non_final_failure_does_not_double_poll() {
    // Listener accepts and immediately drops so TCP/TLS fails fast (non-final).
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let srv = tokio::spawn(async move {
        if let Ok((tcp, _)) = listener.accept().await {
            drop(tcp);
        }
    });

    // QUIC takes 40ms (> 5ms head start) and returns a non-final error inside the 1s grace window.
    let quic: Arc<dyn QuicDialer> = Arc::new(DelayedNonFinalQuicDialer(Duration::from_millis(40)));
    let res = dial_pinned(
        &addr,
        None,
        &addr,
        true,
        Duration::from_millis(5),
        Duration::from_secs(2),
        Some(quic),
    )
    .await;
    assert!(res.stream.is_none());
    assert!(res.err.is_some());
    srv.await.unwrap();
}

#[tokio::test]
async fn resume_token_scoping_across_servers_and_accounts() {
    let dir = temp_dir("resume-scope");
    let (acceptor_a, _fp_a) = spawn_tls_server_cert(&dir);
    let listener_a = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_a = listener_a.local_addr().unwrap().to_string();
    let listener_b = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr_b = listener_b.local_addr().unwrap().to_string();

    let seen_b = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_b_srv = Arc::clone(&seen_b);
    let acceptor_b = acceptor_a.clone();
    let srv_b = tokio::spawn(async move {
        // Server B expects 2 connections:
        // 1) no matching scoped token -> empty resume_token
        // 2) explicit caller-supplied auth_msg.resume_token preserved
        for _ in 0..2 {
            let (tcp, _) = listener_b.accept().await.unwrap();
            let mut tls = acceptor_b.accept(tcp).await.unwrap();
            let f = read_frame_async(&mut tls).await.unwrap();
            let auth = decode::<Authenticate>(Some(&f)).unwrap();
            seen_b_srv.lock().unwrap().push(auth.resume_token);
            let resp = AuthResponse {
                ok: false,
                reason: "denied".to_owned(),
                ..Default::default()
            };
            let _ = write_frame_async(&mut tls, &encode(MSG_AUTH_RESPONSE, &resp).unwrap()).await;
        }
    });

    let seen_a = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_a_srv = Arc::clone(&seen_a);
    let srv_a = tokio::spawn(async move {
        // Server A handles 2 connections: bob (wrong account) and alice (matching account).
        for _ in 0..2 {
            let (tcp, _) = listener_a.accept().await.unwrap();
            let mut tls = acceptor_a.accept(tcp).await.unwrap();
            let f = read_frame_async(&mut tls).await.unwrap();
            let auth = decode::<Authenticate>(Some(&f)).unwrap();
            seen_a_srv.lock().unwrap().push(auth.resume_token);
            let resp = AuthResponse {
                ok: false,
                reason: "denied".to_owned(),
                ..Default::default()
            };
            let _ = write_frame_async(&mut tls, &encode(MSG_AUTH_RESPONSE, &resp).unwrap()).await;
        }
    });

    let cm = ConnManager::new(ConnConfig {
        identity: Some(Identity::generate("Scope").unwrap()),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    cm.set_resume_token(&addr_a, "alice", Zeroizing::new("secret-tok-a".to_owned()));
    assert_eq!(*cm.resume_token_snapshot(), "secret-tok-a");

    // 1. Connecting to Server B as alice must NOT leak Server A's token.
    let _ = cm
        .connect_with(
            &addr_b,
            &addr_b,
            Authenticate {
                username: "alice".to_owned(),
                ..Default::default()
            },
            None,
        )
        .await;

    // 2. Explicit caller-supplied resume_token is preserved when no scoped token matches.
    let _ = cm
        .connect_with(
            &addr_b,
            &addr_b,
            Authenticate {
                username: "alice".to_owned(),
                resume_token: "explicit-caller-tok".to_owned(),
                ..Default::default()
            },
            None,
        )
        .await;

    // 3. Connecting to Server A as bob must NOT leak alice's token.
    let _ = cm
        .connect_with(
            &addr_a,
            &addr_a,
            Authenticate {
                username: "bob".to_owned(),
                ..Default::default()
            },
            None,
        )
        .await;

    // 4. Connecting to Server A as alice MUST reuse the scoped token.
    let _ = cm
        .connect_with(
            &addr_a,
            &addr_a,
            Authenticate {
                username: "alice".to_owned(),
                ..Default::default()
            },
            None,
        )
        .await;

    srv_b.await.unwrap();
    srv_a.await.unwrap();
    assert_eq!(
        *seen_b.lock().unwrap(),
        vec!["".to_owned(), "explicit-caller-tok".to_owned()]
    );
    assert_eq!(
        *seen_a.lock().unwrap(),
        vec!["".to_owned(), "secret-tok-a".to_owned()]
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn lobby_privacy_serializes_concurrent_toggles() {
    let cm = ConnManager::new(ConnConfig {
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, mut server) = attach_duplex(&cm);
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "c-lp",
        "u-lp",
        "d-lp",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities {
            lobby_privacy: true,
            ..Default::default()
        },
    );

    let srv = tokio::spawn(async move {
        let mut received = Vec::new();
        for _ in 0..2 {
            let f = read_frame_async(&mut server).await.unwrap();
            assert_eq!(MessageType(f.msg_type), MSG_SET_STATUS);
            let req = decode::<SetStatus>(Some(&f)).unwrap();
            let hidden = req.hide_lobby_presence.expect("hide_lobby_presence");
            received.push(hidden);
            tokio::time::sleep(Duration::from_millis(30)).await;
            write_frame_async(
                &mut server,
                &encode(
                    MSG_STATUS_SAVED,
                    &StatusSaved {
                        client_id: "c-lp".to_owned(),
                        hide_lobby_presence: Some(hidden),
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
            .await
            .unwrap();
        }
        received
    });

    // Launch two concurrent toggles; the dedicated lobby_privacy_mu must serialize
    // the full snapshot -> request -> state-commit sequence cleanly.
    let cm1 = Arc::clone(&cm);
    let cm2 = Arc::clone(&cm);
    let t1 = tokio::spawn(async move { apply_connection_lobby_privacy(&cm1, true).await });
    tokio::time::sleep(Duration::from_millis(5)).await;
    let t2 = tokio::spawn(async move { apply_connection_lobby_privacy(&cm2, false).await });

    t1.await.unwrap().expect("first toggle");
    t2.await.unwrap().expect("second toggle");
    let order = srv.await.unwrap();
    assert_eq!(order, vec![true, false]);

    // A redundant toggle to the already-applied value (`false`) must be a no-op (no frame sent).
    apply_connection_lobby_privacy(&cm, false)
        .await
        .expect("idempotent false");
    cm.disconnect().await;
}

#[test]
fn media_roster_user_joined_installs_initial_media_device_and_status() {
    let mut roster = MediaRoster::new();
    roster.note_snapshot(
        br#"{"root_channels":[{"id":7,"clients":[{"client_id":"self","unique_id":"u-self","media_device":"dev-self","status":"online","channel_id":7}]}]}"#,
    );

    // Visible newcomer announces media_device and status directly in user_joined.
    roster.note_event(
        r#"{"type":"user_joined","data":{"client_id":"c-new","unique_id":"u-new","channel_id":7,"status":"online","media_device":"dev-new"}}"#,
    );
    // Invisible newcomer announces media_device and status="invisible" directly in user_joined.
    roster.note_event(
        r#"{"type":"user_joined","data":{"client_id":"c-inv","unique_id":"u-inv","channel_id":7,"status":"invisible","media_device":"dev-inv"}}"#,
    );

    let ok_req = MediaKeyRequest {
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: MediaControlScope {
            scope_type: "channel-media".to_owned(),
            id: "7".to_owned(),
        },
        principal: "u-new".to_owned(),
        device: "dev-new".to_owned(),
        ..Default::default()
    };
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &ok_req)
            .is_ok()
    );

    let inv_req = MediaKeyRequest {
        principal: "u-inv".to_owned(),
        device: "dev-inv".to_owned(),
        ..ok_req
    };
    assert!(
        roster
            .check_channel_media_key_target("self", "dev-self", &inv_req)
            .is_err()
    );
}

#[tokio::test]
async fn rules_acceptance_republishes_signed_e2e_key_record() {
    let sink = RecordingSink::new();
    let id = Identity::generate("Rules").unwrap();
    let uid = id.unique_id().unwrap();
    let (expected_pub, _) = id.x25519().unwrap();
    let cm = ConnManager::new(ConnConfig {
        sink: Some(sink.clone()),
        identity: Some(id),
        heartbeat_interval: Duration::ZERO,
        ..Default::default()
    });
    let (_ep, mut server) = attach_duplex(&cm);
    cm.configure_session_for_test(
        "127.0.0.1:9987",
        "c-rules",
        &uid,
        "dev-rules",
        AUTHORIZATION_MODEL_ROLES_V1,
        ConnCapabilities::default(),
    );

    // 1. Rules prompt sets rules_pending (no KeyPublish yet).
    write_frame_async(
        &mut server,
        &encode(
            MSG_SERVER_RULES,
            &ServerRules {
                text: "Be respectful".to_owned(),
                hash: "rules-v1".to_owned(),
            },
        )
        .unwrap(),
    )
    .await
    .unwrap();
    // 2. Null payload must NOT clear rules_pending or publish a key.
    write_frame_async(
        &mut server,
        &Frame::new(MSG_SERVER_RULES.raw(), b"null".to_vec()),
    )
    .await
    .unwrap();
    // 3. Acceptance ACK (empty text & hash) MUST republish the signed E2EE key record!
    write_frame_async(
        &mut server,
        &encode(MSG_SERVER_RULES, &ServerRules::default()).unwrap(),
    )
    .await
    .unwrap();

    let kp_frame = tokio::time::timeout(Duration::from_secs(2), read_frame_async(&mut server))
        .await
        .expect("key publish timeout")
        .expect("key publish frame");
    assert_eq!(MessageType(kp_frame.msg_type), MSG_KEY_PUBLISH);
    let kp = decode::<KeyPublish>(Some(&kp_frame)).unwrap();
    let parsed =
        noxa_e2ee::parse_key_record(&kp.public_key, &uid).expect("valid signed key record");
    assert_eq!(parsed.public_key(), expected_pub);
    assert_eq!(sink.count("server_rules"), 3);
    assert_eq!(sink.count("servererror"), 0);
    cm.disconnect().await;
}

#[test]
fn stream_diagnostic_exporter_recovers_from_poisoned_mutex() {
    let exporter = Arc::new(StreamDiagnosticExporter::new());
    let exp_clone = Arc::clone(&exporter);
    let _ = std::thread::spawn(move || {
        let _ = exp_clone.save_with(r#"{"ok":true}"#, || -> Result<Option<PathBuf>, String> {
            panic!("simulated dialog panic");
        });
    })
    .join();

    // After a panic while holding the gate, subsequent exports recover instead of
    // returning Busy permanently.
    let outcome = exporter.save_with(r#"{"ok":true}"#, || Ok(None));
    assert_eq!(outcome, SaveDiagnosticOutcome::Cancelled);
}

#[tokio::test]
async fn concurrent_plaintext_dial_cannot_clobber_attached_tls_transfer_metadata() {
    let dir = temp_dir("tls-bound-transport");
    let (_acceptor, fp) = spawn_tls_server_cert(&dir);
    let cert_der = b"attached-tls-leaf-cert-der".to_vec();

    // Start a plaintext listener that rejects TLS and accepts plaintext fallback.
    let plain_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind plain");
    let plain_addr = plain_listener.local_addr().unwrap().to_string();
    let plain_srv = tokio::spawn(async move {
        // 1st connection: TLS ClientHello -> send garbage to force plaintext fallback.
        if let Ok((mut s, _)) = plain_listener.accept().await {
            let _ = s.write_all(b"not tls\n").await;
        }
        // 2nd connection: plaintext dial -> hold open briefly so connect_with does not install.
        if let Ok((mut s, _)) = plain_listener.accept().await {
            let _ = read_frame_async(&mut s).await;
            let reject = encode(
                MSG_AUTH_RESPONSE,
                &AuthResponse {
                    ok: false,
                    reason: "rejected".to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            let _ = write_frame_async(&mut s, &reject).await;
        }
    });

    let cm = ConnManager::new(ConnConfig {
        allow_plaintext: true,
        ..Default::default()
    });
    let (client_stream, _server_stream) = tokio::io::duplex(16 * 1024);
    cm.set_tls_metadata_for_test(true, &fp, false);
    cm.set_peer_certificate_der_for_test(cert_der.clone());
    cm.attach_stream(DialedStream {
        stream: Box::new(client_stream),
        transport: TransportKind::TcpTls,
        remote_addr: Some("127.0.0.1:12333".to_owned()),
    });

    let before = cm.transfer_target_snapshot().expect("attached snapshot");
    assert!(before.tls_used);
    assert_eq!(before.fingerprint, fp);
    assert_eq!(before.peer_certificate_der, cert_der);

    // A second connect_with dialing a plaintext server fails auth without installing.
    let err = cm
        .connect_with(&plain_addr, &plain_addr, Authenticate::default(), None)
        .await
        .expect_err("second connect should be rejected");
    assert!(err.to_string().contains("rejected"), "err={err}");

    // The still-installed TLS transport must retain its original TLS metadata so
    // transfer target resolution cannot be downgraded to plaintext.
    let after = cm
        .transfer_target_snapshot()
        .expect("still attached snapshot");
    assert!(after.tls_used, "installed transport must remain TLS");
    assert_eq!(after.fingerprint, fp);
    assert_eq!(after.peer_certificate_der, cert_der);
    assert_eq!(after.transfer_epoch, before.transfer_epoch);

    let err_downgrade = noxa_client::app::files::resolve_ft_target(
        &cm,
        &noxa_netproto::FileTransferInitResponse {
            port: 12334,
            tls: false,
            ..Default::default()
        },
    )
    .expect_err("must still refuse plaintext transfer port");
    assert!(
        err_downgrade.contains("plaintext"),
        "unexpected err: {err_downgrade}"
    );

    cm.disconnect().await;
    let _ = plain_srv.await;
    let _ = fs::remove_dir_all(&dir);
}
