#![forbid(unsafe_code)]

//! End-to-end composition integration test for `noxa-cmd-server`:
//! boots the composed `TcpServer` with ALL 4 `CompositeExtensionDispatcher`
//! extensions (`RolesAdminExtension`, `ChatContentExtension`,
//! `FilesAssetsExtension`, `MediaExtension` sharing `Arc<ConversationFileAccess>`)
//! alongside `noxa-health` (`/readyz` gate 503 -> 200, `/metrics` with
//! `noxa_eventbus_*`, loopback `/debug/streams` & `/debug/voice`, `/hooks/`
//! incoming webhook route, opt-in `/debug/pprof/`), performs a real loopback
//! TLS 1.3 client handshake verifying auth and capability negotiation across
//! all extensions, and asserts clean graceful shutdown.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use http::{Method, Request, StatusCode};
use http_body_util::{BodyExt as _, Empty};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use noxa_auth::{Ban, User};
use noxa_authorization::Capability;
use noxa_broadcast::{Broadcaster, Observers as BroadcastObservers};
use noxa_config::Config;
use noxa_eventbus::Bus;
use noxa_health::Server as HealthServer;
use noxa_metrics::{Metrics, Sink as MetricsSink};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthResponse, Authenticate, CAPABILITY_AUDIO_STATE,
    CAPABILITY_LINK_PREVIEW, CAPABILITY_MEDIA_E2EE, MSG_AUTH_RESPONSE, MSG_AUTHENTICATE, decode,
    encode,
};
use noxa_server::{
    AuthBackend, BackendError, ChatContentExtension, CompositeExtensionDispatcher, Deps,
    FilesAssetsExtension, IncomingWebhookProcessor, MediaE2eeConfig, MediaExtension,
    RolesAdminExtension, StaticRoleAuthority, TcpServer, WebRtcMediaVoiceBackend,
    WebRtcVoiceBackend, read_frame_limit_async, write_frame_async,
};
use noxa_state::{Channel as StateChannel, Manager as StateManager};
use noxa_webrtc::{
    Engine as WebRtcEngine, MediaPolicy, NetworkConfig, Router as WebRtcRouter, VideoBounds,
    Voice as WebRtcVoice,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio_rustls::TlsConnector;

use noxa_cmd_server::adapters::{
    BusEventHook, incoming_webhook_http_handler, metrics_http_handler,
    register_diagnostic_endpoints,
};
use noxa_cmd_server::{register_event_bus_metrics, register_pprof_endpoints};

struct GuestAuthBackend;

#[async_trait]
impl AuthBackend for GuestAuthBackend {
    async fn authenticate_identifier(
        &self,
        _identifier: &str,
        _password: &str,
    ) -> Result<Option<User>, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn authenticate_identity_challenge(
        &self,
        _unique_id: &str,
        _server_binding: &str,
        _challenge: &[u8],
        _signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        Ok((String::new(), false))
    }

    async fn lookup_user(&self, _unique_id: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_user_by_public_key(&self, _public_key: &str) -> Result<User, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn lookup_active_ban(
        &self,
        _unique_id: &str,
        _ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        Ok(None)
    }

    async fn bind_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
        _proven: bool,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn set_e2e_public_key(
        &self,
        _user_id: i64,
        _public_key: &str,
    ) -> Result<(), BackendError> {
        Ok(())
    }

    async fn get_e2e_public_key(&self, _unique_id: &str) -> Result<String, BackendError> {
        Ok(String::new())
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "noxa-cmd-server-e2e-{tag}-{}-{n}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// TOFU fingerprint verifier for the ephemeral self-signed loopback cert.
#[derive(Debug)]
struct PinnedFingerprintVerifier {
    expected_fp: String,
    provider: rustls::crypto::CryptoProvider,
}

impl ServerCertVerifier for PinnedFingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = noxa_tlscert::fingerprint_der(end_entity.as_ref());
        if got == self.expected_fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "fingerprint mismatch: got {got}, want {}",
                self.expected_fp
            )))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

async fn http_get(addr: SocketAddr, path: &str) -> (StatusCode, String) {
    let stream = TcpStream::connect(addr).await.expect("connect health HTTP");
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .expect("http1 handshake");
    tokio::spawn(async move {
        let _ = conn.await;
    });
    let req = Request::builder()
        .method(Method::GET)
        .uri(path)
        .header("host", addr.to_string())
        .body(Empty::<Bytes>::new())
        .unwrap();
    let resp = sender.send_request(req).await.expect("send request");
    let status = resp.status();
    let body = resp.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_end_to_end_composed_server_tls13_extensions_and_health() {
    let tmp = temp_dir("composed");
    let tls_dir = tmp.join("tls");
    let file_root = tmp.join("files");
    std::fs::create_dir_all(&file_root).unwrap();

    // 1. Mint one shared TLS 1.3 cert via noxa-tlscert (zero ring, aws-lc-rs).
    let (tls_cert, tls_fp) = noxa_tlscert::ensure(&tls_dir, None, None, &["localhost", "noXa"])
        .expect("mint self-signed TLS cert");

    // 2. Construct core state, broadcaster, event bus, metrics, WebRTC SFU.
    let state = Arc::new(StateManager::new());
    state.add_channel(StateChannel {
        channel_id: 1,
        name: "Lobby".to_owned(),
        ..Default::default()
    });
    let metrics = Arc::new(Metrics::with_build_info("0.7.1-test", "deadbeef"));
    let bus = Bus::new();
    register_event_bus_metrics(&metrics, bus.clone());

    let broadcaster = Broadcaster::new(Some(Arc::clone(&state)), BroadcastObservers::default());
    {
        let bus_tap = bus.clone();
        broadcaster.set_event_tap(Some(Arc::new(move |kind: &str, data: &[u8]| {
            bus_tap.publish(kind, data);
        })));
    }

    let engine = WebRtcEngine::new_with_media_policy(
        &[],
        false,
        NetworkConfig::default(),
        VideoBounds::default(),
        MediaPolicy { e2ee: true },
    )
    .expect("webrtc engine");
    let router = WebRtcRouter::new();
    let voice = WebRtcVoice::new(Arc::clone(&engine), Arc::clone(&router));

    // 3. Compose ALL 4 `noxa-server` extensions sharing `Arc<ConversationFileAccess>`.
    let mut media_builder = MediaExtension::builder();
    media_builder.voice = Some(Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&voice))));
    media_builder.e2ee = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let media_ext = media_builder.build();

    let content_ext = Arc::new(ChatContentExtension::new());
    let shared_conv_files = content_ext.conversation_file_access();
    let files_ext = Arc::new(
        FilesAssetsExtension::new()
            .with_conversation_file_access(Arc::clone(&shared_conv_files))
            .with_asset_root(&file_root),
    );
    let roles_ext = Arc::new(RolesAdminExtension::new());

    // Confirm shared ConversationFileAccess Arc is identical across both extensions.
    assert!(Arc::ptr_eq(
        &shared_conv_files,
        files_ext.conversation_file_access()
    ));

    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&roles_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&content_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&files_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&media_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
    ]));

    let authority = Arc::new(StaticRoleAuthority::with_everyone_caps(
        1,
        &[
            Capability::VIEW_CHANNEL,
            Capability::CONNECT,
            Capability::SPEAK,
            Capability::SEND_MESSAGES,
        ],
    ));

    let mut cfg = Config::default();
    cfg.allow_anonymous = true;
    cfg.dev_mode = true;
    cfg.tls_enabled = true;
    cfg.max_clients = 128;
    cfg.client_timeout_seconds = 60;
    cfg.tcp_addr = "127.0.0.1:0".to_owned();
    cfg.file_root = file_root.to_string_lossy().into_owned();

    let tcp_server = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(broadcaster.clone()),
            auth: Some(Arc::new(GuestAuthBackend)),
            voice: Some(Arc::new(WebRtcVoiceBackend::new(Arc::clone(&voice)))),
            authority: Some(authority),
            metrics: Some(Arc::clone(&metrics) as Arc<dyn MetricsSink>),
            event_bus: Some(Arc::new(BusEventHook::new(bus.clone()))),
            extension_dispatcher: Some(composite),
            olm_admission_enabled: true,
            media_e2ee: true,
            media_limits_management: true,
            ..Default::default()
        },
    );
    tcp_server.use_tls_material(tls_cert, tls_fp.clone());
    media_ext.install_voice_handlers(&tcp_server);

    // 4. Boot `noxa-health` with `/readyz` gated on `serving_ready`, `/metrics`,
    //    `/debug/voice`, `/debug/streams`, `/hooks/`, and opt-in `/debug/pprof/`.
    let serving_ready = Arc::new(AtomicBool::new(false));
    let ready_flag = Arc::clone(&serving_ready);
    let health_server = Arc::new(HealthServer::new(
        "127.0.0.1:0",
        Some(Arc::new(move || {
            let ready = Arc::clone(&ready_flag);
            Box::pin(async move {
                if ready.load(Ordering::Acquire) {
                    Ok(())
                } else {
                    Err("server startup is not complete".to_owned())
                }
            })
        })),
    ));
    health_server.set_version("0.7.1-test");
    health_server.handle_local_get("/metrics", metrics_http_handler(Arc::clone(&metrics)));
    register_pprof_endpoints(&health_server, true);
    register_diagnostic_endpoints(
        &health_server,
        Arc::clone(&tcp_server),
        Arc::clone(&media_ext),
    );
    health_server.handle(
        "/hooks/",
        incoming_webhook_http_handler(
            Arc::clone(&tcp_server),
            Arc::clone(&content_ext),
            Arc::new(IncomingWebhookProcessor::new()),
        ),
    );

    let (health_addr_tx, health_addr_rx) = oneshot::channel();
    let hs_start = Arc::clone(&health_server);
    let health_task = tokio::spawn(async move {
        hs_start
            .start_notifying(Some(health_addr_tx))
            .await
            .expect("health server clean exit");
    });
    let health_addr = tokio::time::timeout(Duration::from_secs(3), health_addr_rx)
        .await
        .expect("health listen timeout")
        .expect("health addr");

    // Verify /readyz returns 503 BEFORE serving_ready flips to true.
    let (st_before, _) = http_get(health_addr, "/readyz").await;
    assert_eq!(st_before, StatusCode::SERVICE_UNAVAILABLE);

    // Start composed TCP TLS 1.3 control server.
    let ts_start = Arc::clone(&tcp_server);
    let tcp_task = tokio::spawn(async move {
        ts_start.start().await.expect("tcp server clean exit");
    });
    tokio::time::timeout(Duration::from_secs(3), tcp_server.wait_started())
        .await
        .expect("tcp started");
    let tcp_addr = tcp_server.local_addr().expect("bound tcp addr");

    // Flip readiness gate and wait past the 1-second `/readyz` cache TTL.
    serving_ready.store(true, Ordering::Release);
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let (st_after, body_after) = http_get(health_addr, "/readyz").await;
    assert_eq!(st_after, StatusCode::OK, "readyz body: {body_after}");

    // 5. Real loopback TLS 1.3 client handshake verifying pinned cert, guest auth,
    //    and negotiated capabilities across extensions.
    let provider = noxa_tlscert::provider();
    let verifier = Arc::new(PinnedFingerprintVerifier {
        expected_fp: tls_fp,
        provider: provider.clone(),
    });
    let client_tls = ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_tls));
    let raw_tcp = TcpStream::connect(tcp_addr)
        .await
        .expect("connect tls control");
    let mut tls_stream = connector
        .connect(ServerName::try_from("localhost").unwrap(), raw_tcp)
        .await
        .expect("TLS 1.3 handshake with pinned cert");

    let auth_frame = encode(
        MSG_AUTHENTICATE,
        &Authenticate {
            nickname: "E2EGuest".to_owned(),
            anonymous: true,
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()],
            client_version: "0.7.1".to_owned(),
            ..Default::default()
        },
    )
    .expect("encode Authenticate");
    write_frame_async(&mut tls_stream, &auth_frame)
        .await
        .expect("write Authenticate");

    let resp_frame = tokio::time::timeout(
        Duration::from_secs(3),
        read_frame_limit_async(&mut tls_stream, 1 << 20),
    )
    .await
    .expect("read auth response timeout")
    .expect("read auth response");
    assert_eq!(resp_frame.msg_type, MSG_AUTH_RESPONSE.raw());
    let auth_resp: AuthResponse = decode(Some(&resp_frame)).expect("decode AuthResponse");
    assert!(auth_resp.ok, "guest auth failed: {}", auth_resp.reason);
    assert_eq!(auth_resp.authorization_model, AUTHORIZATION_MODEL_ROLES_V1);
    assert!(
        auth_resp
            .capabilities
            .iter()
            .any(|c| c == CAPABILITY_LINK_PREVIEW),
        "missing FilesAssetsExtension capability: {:?}",
        auth_resp.capabilities
    );
    assert!(
        auth_resp
            .capabilities
            .iter()
            .any(|c| c == CAPABILITY_AUDIO_STATE),
        "missing MediaExtension audio capability: {:?}",
        auth_resp.capabilities
    );
    assert!(
        auth_resp
            .capabilities
            .iter()
            .any(|c| c == CAPABILITY_MEDIA_E2EE),
        "missing MediaExtension E2EE capability: {:?}",
        auth_resp.capabilities
    );

    // 6. Verify loopback HTTP diagnostics, metrics, pprof, and incoming webhook wiring.
    let (st_streams, body_streams) = http_get(health_addr, "/debug/streams").await;
    assert_eq!(st_streams, StatusCode::OK, "streams body: {body_streams}");

    let (st_voice, body_voice) = http_get(health_addr, "/debug/voice").await;
    assert_eq!(st_voice, StatusCode::OK, "voice body: {body_voice}");

    let (st_metrics, body_metrics) = http_get(health_addr, "/metrics").await;
    assert_eq!(st_metrics, StatusCode::OK);
    assert!(body_metrics.contains("noxa_eventbus_subscribers"));
    assert!(body_metrics.contains("noxa_eventbus_published_total"));

    let (st_pprof, _) = http_get(health_addr, "/debug/pprof/").await;
    assert_eq!(st_pprof, StatusCode::OK);

    // GET on /hooks/ returns 405 Method Not Allowed from IncomingWebhookProcessor.
    let (st_hooks, _) = http_get(health_addr, "/hooks/invalid").await;
    assert_eq!(st_hooks, StatusCode::METHOD_NOT_ALLOWED);

    // 7. Clean graceful shutdown of all services.
    drop(tls_stream);
    health_server
        .shutdown(Duration::from_secs(3))
        .await
        .expect("health shutdown");
    tcp_server
        .shutdown(Duration::from_secs(3))
        .await
        .expect("tcp shutdown");
    health_task.await.unwrap();
    tcp_task.await.unwrap();
    engine.close();
    bus.close();
    broadcaster.close();

    let _ = std::fs::remove_dir_all(&tmp);
}
