#![forbid(unsafe_code)]

//! Live multi-client (3-party: Alice, Bob, Charlie) QUIC + E2EE + voice/group
//! calling integration tests against a full composed `noxa-server`.
//!
//! Exercises:
//! 1. `ServerReconcileMediaHooks::remove_channel_icon` on an iconless channel
//!    (no `icons/` directory) returns `Ok(())`; all 3 clients connect over live
//!    QUIC/TLS 1.3, complete Ed25519 challenge-response auth, and publish
//!    signed X25519 E2EE keys (`MSG_KEY_PUBLISH`) without stream reset.
//! 2. Signed E2EE key directory exchange (`MSG_KEY_REQUEST` / `MSG_KEY_RESPONSE`)
//!    and signature verification across Alice, Bob, and Charlie.
//! 3. End-to-end encrypted 1:1 DMs (`seal_dm` / `open_dm` via `MSG_CHAT_SEND`)
//!    with wire-opacity and wrong-key rejection checks.
//! 4. 3-client concurrent channel voice join (`MSG_JOIN_CHANNEL`), encrypted
//!    `ChannelKey` distribution & unsealing (`unseal_channel_key`), channel E2EE
//!    chat (`seal_scope` / `open_scope`), and `noxa-framecrypt` Opus Media E2EE
//!    across 3 simultaneous senders + epoch rotation.
//! 5. 3-client private group call (`PrivateCallsManager` with 3 participants):
//!    start -> Bob & Charlie accept -> full 3-way mesh E2EE WebRTC SDP signaling
//!    (`Alice<->Bob`, `Alice<->Charlie`, `Bob<->Charlie`) authenticated via
//!    `open_private_call_description` -> Charlie leaves while Alice+Bob stay
//!    active -> Bob leaves ending the call cleanly -> history verified.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use noxa_auth::{
    Ban, User, generate_identity_key_pair, sign_login_challenge, unique_id_from_public_key,
};
use noxa_authorization::{Capability, ChannelPolicy, Role, RolePolicy};
use noxa_broadcast::{Broadcaster, Observers as BroadcastObservers};
use noxa_client::e2ee::{
    open_dm, open_scope, seal_dm, seal_scope, signed_e2e_key_record, unseal_channel_key,
};
use noxa_client::identity::Identity;
use noxa_client::runtime::{PrivateCallDescription, open_private_call_description};
use noxa_cmd_server::adapters::ServerReconcileMediaHooks;
use noxa_config::Config;
use noxa_e2ee::{generate_x25519, parse_key_record};
use noxa_framecrypt::{Encryptor as FrameEncryptor, Error as FrameCryptError};
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthChallenge, AuthResponse, AuthSignature, Authenticate,
    CLIENT_FEATURE_BOUND_LOGIN, CallRequest, CallResult, CallSession, CallSignal, ChannelKey,
    ChatBroadcast, ChatSend, Conversation, ConversationMember, Frame, JoinChannel, KeyPublish,
    KeyRequest, KeyResponse, MSG_AUTH_CHALLENGE, MSG_AUTH_RESPONSE, MSG_AUTH_SIGNATURE,
    MSG_AUTHENTICATE, MSG_CALL_REQUEST, MSG_CALL_RESULT, MSG_CHANNEL_KEY, MSG_CHAT_SEND, MSG_EVENT,
    MSG_JOIN_CHANNEL, MSG_KEY_PUBLISH, MSG_KEY_REQUEST, MSG_KEY_RESPONSE, WireEncode, decode,
    encode,
};
use noxa_olmdir::server_binding;
use noxa_quicconn::quinn::Endpoint;
use noxa_quicconn::{QuicConn, client_config as quic_client_config};
use noxa_recorder::{ChannelRecorder, Config as RecorderConfig};
use noxa_server::{
    AuthBackend, BackendError, ChatContentExtension, ChatKeyManager, CompositeExtensionDispatcher,
    Deps, EVENT_PRIVATE_CALL, EVENT_PRIVATE_CALL_SIGNAL, FilesAssetsExtension, GroupCallBuilderFn,
    MediaE2eeConfig, MediaExtension, PrivateCallStore, ReconcileMediaHooks, RoleAuthorityBackend,
    RolesAdminExtension, ScopeKeyStore, StaticRoleAuthority, TcpServer, WebRtcMediaVoiceBackend,
    WebRtcVoiceBackend, read_frame_limit_async, write_frame_async,
};
use noxa_state::{Channel as StateChannel, Manager as StateManager};
use noxa_tlscert::{Certificate, ensure as ensure_tls_cert, fingerprint_der, provider};
use noxa_webrtc::{
    Engine as WebRtcEngine, MediaPolicy, NetworkConfig, Router as WebRtcRouter, VideoBounds,
    Voice as WebRtcVoice,
};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

#[derive(Debug)]
struct PinnedVerifier {
    expected_fp: String,
    crypto: rustls::crypto::CryptoProvider,
}

impl ServerCertVerifier for PinnedVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let got = fingerprint_der(end_entity.as_ref());
        if got == self.expected_fp {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General(format!(
                "fingerprint mismatch: got {got}, expected {}",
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
            &self.crypto.signature_verification_algorithms,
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
            &self.crypto.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto
            .signature_verification_algorithms
            .supported_schemes()
    }
}

struct MultiUserAuth {
    users: Mutex<HashMap<String, (User, String)>>,
    pubkeys: Mutex<HashMap<String, String>>,
    e2e_keys: Mutex<HashMap<String, String>>,
}

impl MultiUserAuth {
    fn new() -> Self {
        Self {
            users: Mutex::new(HashMap::new()),
            pubkeys: Mutex::new(HashMap::new()),
            e2e_keys: Mutex::new(HashMap::new()),
        }
    }

    fn register(&self, id: i64, unique_id: &str, nickname: &str, ed25519_pub_b64: &str) {
        self.users.lock().unwrap().insert(
            unique_id.to_owned(),
            (
                User {
                    id,
                    unique_id: unique_id.to_owned(),
                    nickname: nickname.to_owned(),
                    display_name: String::new(),
                    is_bot: false,
                },
                ed25519_pub_b64.to_owned(),
            ),
        );
        self.pubkeys
            .lock()
            .unwrap()
            .insert(ed25519_pub_b64.to_owned(), unique_id.to_owned());
    }
}

#[async_trait]
impl AuthBackend for MultiUserAuth {
    async fn authenticate_identifier(
        &self,
        _identifier: &str,
        _password: &str,
    ) -> Result<Option<User>, BackendError> {
        Err(BackendError::UserNotFound)
    }

    async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        let (_, pub_key) = self
            .users
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .ok_or(BackendError::UserNotFound)?;
        noxa_auth::verify_login_challenge(&pub_key, server_binding, challenge, signature)
            .map_err(|_| BackendError::NotFound)?;
        Ok((pub_key, true))
    }

    async fn lookup_user(&self, unique_id: &str) -> Result<User, BackendError> {
        self.users
            .lock()
            .unwrap()
            .get(unique_id)
            .map(|(u, _)| u.clone())
            .ok_or(BackendError::UserNotFound)
    }

    async fn lookup_user_by_public_key(&self, public_key: &str) -> Result<User, BackendError> {
        let uid = self
            .pubkeys
            .lock()
            .unwrap()
            .get(public_key)
            .cloned()
            .ok_or(BackendError::UserNotFound)?;
        self.lookup_user(&uid).await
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

    async fn set_e2e_public_key(&self, user_id: i64, public_key: &str) -> Result<(), BackendError> {
        let uid = self
            .users
            .lock()
            .unwrap()
            .values()
            .find(|(u, _)| u.id == user_id)
            .map(|(u, _)| u.unique_id.clone());
        if let Some(uid) = uid {
            self.e2e_keys
                .lock()
                .unwrap()
                .insert(uid, public_key.to_owned());
        }
        Ok(())
    }

    async fn get_e2e_public_key(&self, unique_id: &str) -> Result<String, BackendError> {
        Ok(self
            .e2e_keys
            .lock()
            .unwrap()
            .get(unique_id)
            .cloned()
            .unwrap_or_default())
    }
}

struct InMemoryCallStore {
    groups: Mutex<HashMap<String, Conversation>>,
    calls: Mutex<HashMap<String, CallSession>>,
}

impl InMemoryCallStore {
    fn new() -> Self {
        Self {
            groups: Mutex::new(HashMap::new()),
            calls: Mutex::new(HashMap::new()),
        }
    }

    fn seed_group(&self, conv: Conversation) {
        self.groups.lock().unwrap().insert(conv.id.clone(), conv);
    }
}

#[async_trait]
impl PrivateCallStore for InMemoryCallStore {
    async fn save_private_call(&self, call: &CallSession) -> Result<(), BackendError> {
        self.calls
            .lock()
            .unwrap()
            .insert(call.id.clone(), call.clone());
        Ok(())
    }

    async fn private_call_history(&self, uid: &str) -> Result<Vec<CallSession>, BackendError> {
        let mut out: Vec<CallSession> = self
            .calls
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.participants.iter().any(|p| p.unique_id == uid))
            .cloned()
            .collect();
        out.sort_by_key(|a| std::cmp::Reverse(a.created_at));
        Ok(out)
    }

    async fn private_call_history_before(
        &self,
        uid: &str,
        _before_id: &str,
    ) -> Result<Option<Vec<CallSession>>, BackendError> {
        let list = self.private_call_history(uid).await?;
        Ok(Some(list))
    }

    async fn start_private_group_call(
        &self,
        _uid: &str,
        group_id: &str,
        build: GroupCallBuilderFn,
    ) -> Result<CallSession, BackendError> {
        let group = self
            .groups
            .lock()
            .unwrap()
            .get(group_id)
            .cloned()
            .ok_or(BackendError::NotFound)?;
        let call = build(group).await?;
        self.save_private_call(&call).await?;
        Ok(call)
    }
}

struct InMemoryChatKeyStore {
    next_id: Mutex<HashMap<i64, u32>>,
    keys: Mutex<HashMap<(i64, u32), noxa_store::ScopeKey>>,
    current: Mutex<HashMap<i64, u32>>,
}

impl InMemoryChatKeyStore {
    fn new() -> Self {
        Self {
            next_id: Mutex::new(HashMap::new()),
            keys: Mutex::new(HashMap::new()),
            current: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl ScopeKeyStore for InMemoryChatKeyStore {
    async fn count_scope_keys(&self) -> Result<i64, BackendError> {
        Ok(self.keys.lock().unwrap().len() as i64)
    }

    async fn alloc_scope_key_id(&self, scope: i64) -> Result<u32, BackendError> {
        let mut map = self.next_id.lock().unwrap();
        let next = map.entry(scope).or_insert(0);
        *next += 1;
        Ok(*next)
    }

    async fn current_scope_key(
        &self,
        scope: i64,
    ) -> Result<Option<noxa_store::ScopeKey>, BackendError> {
        let cur = self.current.lock().unwrap().get(&scope).copied();
        Ok(cur.and_then(|id| self.keys.lock().unwrap().get(&(scope, id)).cloned()))
    }

    async fn get_scope_key(
        &self,
        scope: i64,
        key_id: u32,
    ) -> Result<Option<noxa_store::ScopeKey>, BackendError> {
        Ok(self.keys.lock().unwrap().get(&(scope, key_id)).cloned())
    }

    async fn insert_scope_key(
        &self,
        scope: i64,
        key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        let row = noxa_store::ScopeKey {
            key_id,
            wrapped: wrapped.to_vec(),
            kek_id,
            created_at: time::OffsetDateTime::now_utc(),
            retired_at: None,
        };
        self.keys.lock().unwrap().insert((scope, key_id), row);
        self.current.lock().unwrap().insert(scope, key_id);
        Ok(())
    }

    async fn rotate_scope_key(
        &self,
        scope: i64,
        new_key_id: u32,
        wrapped: &[u8],
        kek_id: u16,
    ) -> Result<(), BackendError> {
        self.insert_scope_key(scope, new_key_id, wrapped, kek_id)
            .await
    }
}

struct QuicTestClient {
    nickname: String,
    unique_id: String,
    client_id: String,
    ed25519_pub_b64: String,
    x25519_pub: [u8; 32],
    x25519_priv: [u8; 32],
    signed_key_record: String,
    conn: QuicConn,
    _endpoint: Endpoint,
    buffered: Vec<Frame>,
}

impl QuicTestClient {
    async fn connect_and_auth(
        addr: SocketAddr,
        tls_fp: &str,
        nickname: &str,
        auth_store: &MultiUserAuth,
        user_id: i64,
    ) -> Self {
        let (pub_b64, priv_b64) = generate_identity_key_pair().expect("ed25519 keypair");
        let unique_id = unique_id_from_public_key(&pub_b64).expect("unique_id");

        let x_kp = generate_x25519().expect("x25519 keypair");
        let x25519_pub: [u8; 32] = x_kp.public.as_slice().try_into().unwrap();
        let x25519_priv: [u8; 32] = x_kp.private.as_slice().try_into().unwrap();
        let x25519_pub_b64 = BASE64_STD.encode(x25519_pub);
        let mut identity = Identity::default();
        identity.public_key = pub_b64.clone();
        identity.private_key = priv_b64.to_string();
        identity.x25519_public = x25519_pub_b64.clone();
        identity.x25519_private = BASE64_STD.encode(x25519_priv);
        identity.name = nickname.to_owned();
        let signed_key_record =
            signed_e2e_key_record(&identity, &unique_id).expect("sign E2EE key record");

        auth_store.register(user_id, &unique_id, nickname, &pub_b64);

        let crypto = provider();
        let verifier = Arc::new(PinnedVerifier {
            expected_fp: tls_fp.to_owned(),
            crypto,
        });
        let qcfg = quic_client_config(verifier).expect("quic client config");
        let mut endpoint =
            Endpoint::client(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0)).unwrap();
        endpoint.set_default_client_config(qcfg);
        let qconn = endpoint
            .connect(addr, "localhost")
            .unwrap()
            .await
            .expect("QUIC handshake");
        let (send, recv) = qconn.open_bi().await.expect("open QUIC bi stream");
        let mut conn = QuicConn::new(qconn, send, recv);

        // 1. Send MSG_AUTHENTICATE with identity public key & bound-login feature.
        let auth_frame = encode(
            MSG_AUTHENTICATE,
            &Authenticate {
                nickname: nickname.to_owned(),
                public_key: pub_b64.clone(),
                x25519_public_key: x25519_pub_b64.clone(),
                authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()],
                client_features: vec![CLIENT_FEATURE_BOUND_LOGIN.to_owned()],
                client_version: "0.7.1".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();
        write_frame_async(&mut conn, &auth_frame).await.unwrap();

        // 2. Receive MSG_AUTH_CHALLENGE, sign bound challenge, send MSG_AUTH_SIGNATURE.
        let ch_frame = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_limit_async(&mut conn, 1 << 20),
        )
        .await
        .expect("challenge timeout")
        .expect("read challenge");
        assert_eq!(ch_frame.msg_type, MSG_AUTH_CHALLENGE.raw());
        let ch: AuthChallenge = decode(Some(&ch_frame)).unwrap();
        let binding = server_binding(tls_fp).expect("server_binding");
        let sig = sign_login_challenge(priv_b64.as_str(), &binding, &ch.challenge)
            .expect("sign challenge");
        let sig_frame = encode(
            MSG_AUTH_SIGNATURE,
            &AuthSignature {
                unique_id: unique_id.clone(),
                public_key: pub_b64.clone(),
                x25519_public_key: x25519_pub_b64,
                signature: sig.to_vec(),
            },
        )
        .unwrap();
        write_frame_async(&mut conn, &sig_frame).await.unwrap();

        // 3. Receive AuthResponse { ok: true }.
        let resp_frame = tokio::time::timeout(
            Duration::from_secs(5),
            read_frame_limit_async(&mut conn, 1 << 20),
        )
        .await
        .expect("auth response timeout")
        .expect("read auth response");
        assert_eq!(resp_frame.msg_type, MSG_AUTH_RESPONSE.raw());
        let resp: AuthResponse = decode(Some(&resp_frame)).unwrap();
        assert!(resp.ok, "{nickname} auth rejected: {}", resp.reason);
        let client_id = resp.client_id;

        // 4. Immediately publish signed E2EE key record (exact step that failed
        //    with STOP_SENDING(0) when server authorization was poisoned!).
        let pub_frame = encode(
            MSG_KEY_PUBLISH,
            &KeyPublish {
                public_key: signed_key_record.clone(),
            },
        )
        .unwrap();
        write_frame_async(&mut conn, &pub_frame)
            .await
            .expect("MSG_KEY_PUBLISH must succeed over QUIC without peer STOP_SENDING");

        let mut client = Self {
            nickname: nickname.to_owned(),
            unique_id: unique_id.clone(),
            client_id,
            ed25519_pub_b64: pub_b64,
            x25519_pub,
            x25519_priv,
            signed_key_record: signed_key_record.clone(),
            conn,
            _endpoint: endpoint,
            buffered: Vec::new(),
        };

        // Publication barrier: request our own published key record and wait for
        // the server's response so subsequent peer key lookups never race.
        client
            .send(
                MSG_KEY_REQUEST,
                &KeyRequest {
                    unique_id,
                    devices: false,
                },
            )
            .await;
        let own_kr_frame = client
            .recv_matching(Duration::from_secs(5), |f| {
                f.msg_type == MSG_KEY_RESPONSE.raw()
            })
            .await;
        let own_kr: KeyResponse = decode(Some(&own_kr_frame)).unwrap();
        assert_eq!(own_kr.unique_id, client.unique_id);
        assert_eq!(own_kr.public_key, signed_key_record);

        client
    }

    async fn send(&mut self, msg_type: noxa_netproto::MessageType, msg: &impl WireEncode) {
        let frame = encode(msg_type, msg).unwrap();
        write_frame_async(&mut self.conn, &frame).await.unwrap();
    }

    async fn recv_matching<F>(&mut self, timeout: Duration, mut pred: F) -> Frame
    where
        F: FnMut(&Frame) -> bool,
    {
        if let Some(pos) = self.buffered.iter().position(&mut pred) {
            return self.buffered.remove(pos);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "{} timed out waiting for matching frame (buffered={})",
                self.nickname,
                self.buffered.len()
            );
            let frame = match tokio::time::timeout(
                remaining,
                read_frame_limit_async(&mut self.conn, 1 << 20),
            )
            .await
            {
                Ok(Ok(f)) => f,
                Ok(Err(e)) => panic!("{} read frame err: {e:?}", self.nickname),
                Err(_) => {
                    let types: Vec<u16> = self.buffered.iter().map(|f| f.msg_type).collect();
                    let errs: Vec<String> = self
                        .buffered
                        .iter()
                        .filter(|f| f.msg_type == noxa_netproto::MSG_ERROR.raw())
                        .map(|f| String::from_utf8_lossy(&f.payload).into_owned())
                        .collect();
                    panic!(
                        "{} read frame timeout; buffered msg_types={types:?} errors={errs:?}",
                        self.nickname
                    );
                }
            };
            if pred(&frame) {
                return frame;
            }
            self.buffered.push(frame);
        }
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicUsize = AtomicUsize::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("noxa-multi-e2ee-{tag}-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn clone_cert(cert: &Certificate) -> Certificate {
    Certificate {
        chain: cert.chain.clone(),
        key: cert.key.clone_key(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_client_quic_e2ee_chat_voice_and_private_group_call() {
    let tmp = temp_dir("3party");
    let tls_dir = tmp.join("tls");
    let file_root = tmp.join("files");
    std::fs::create_dir_all(&file_root).unwrap();

    let (tls_cert, tls_fp) =
        ensure_tls_cert(&tls_dir, None, None, &["localhost", "127.0.0.1"]).unwrap();

    // 1. Compose full server with Roles, Chat, Files, Media, WebRTC SFU, and PrivateCalls.
    let state = Arc::new(StateManager::new());
    state.add_channel(StateChannel {
        channel_id: 1,
        name: "General Voice".to_owned(),
        ..Default::default()
    });
    let broadcaster = Broadcaster::new(Some(Arc::clone(&state)), BroadcastObservers::default());
    let auth_store = Arc::new(MultiUserAuth::new());
    let call_store = Arc::new(InMemoryCallStore::new());
    let chat_key_store = Arc::new(InMemoryChatKeyStore::new());
    let kek_ring = Arc::new(
        noxa_chatcrypto::load_kek_ring(&tmp.join("chat-kek.key"), "", true)
            .expect("create test KEK ring"),
    );
    let chat_keys = Arc::new(ChatKeyManager::new(
        Some(Arc::clone(&chat_key_store) as Arc<dyn ScopeKeyStore>),
        Some(kek_ring),
        None,
    ));

    let engine = WebRtcEngine::new_with_media_policy(
        &[],
        false,
        NetworkConfig::default(),
        VideoBounds {
            width: 1280,
            height: 720,
        },
        MediaPolicy { e2ee: true },
    )
    .unwrap();
    let router = WebRtcRouter::new();
    let voice = WebRtcVoice::new(Arc::clone(&engine), Arc::clone(&router));
    let recorder = Arc::new(ChannelRecorder::new(RecorderConfig::default(), None));

    let mut media_builder = MediaExtension::builder();
    media_builder.voice = Some(Arc::new(WebRtcMediaVoiceBackend::new(Arc::clone(&voice))));
    media_builder.private_call_store = Some(Arc::clone(&call_store) as Arc<dyn PrivateCallStore>);
    media_builder.e2ee = MediaE2eeConfig {
        media_e2ee: true,
        olm_admission_enabled: true,
        olm_directory_available: true,
    };
    let media_ext = media_builder.build();
    let content_ext = Arc::new(ChatContentExtension::new().with_chat_keys(Arc::clone(&chat_keys)));
    let files_ext = Arc::new(
        FilesAssetsExtension::new()
            .with_conversation_file_access(content_ext.conversation_file_access())
            .with_asset_root(&file_root),
    );
    let roles_ext = Arc::new(RolesAdminExtension::new().with_chat_keys(Arc::clone(&chat_keys)));

    // Verify ServerReconcileMediaHooks::remove_channel_icon succeeds on an iconless
    // channel (the exact bug that previously poisoned noxa-authorization on orderotto-dev).
    let reconcile_hooks = ServerReconcileMediaHooks::new(
        Arc::clone(&media_ext),
        Arc::clone(&voice),
        Arc::clone(&recorder),
        Some(Arc::clone(&call_store) as Arc<dyn PrivateCallStore>),
        None,
        file_root.clone(),
    );
    reconcile_hooks
        .remove_channel_icon(118)
        .expect("removing missing channel icon must not fail reconciliation");

    let composite = Arc::new(CompositeExtensionDispatcher::new(vec![
        Arc::clone(&roles_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&content_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&files_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
        Arc::clone(&media_ext) as Arc<dyn noxa_server::ExtensionDispatcher>,
    ]));

    let policy = RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".to_owned(),
            permissions: vec![
                Capability::VIEW_CHANNEL,
                Capability::CONNECT,
                Capability::SPEAK,
                Capability::SEND_MESSAGES,
                Capability::POKE_MEMBERS,
            ],
            ..Default::default()
        }],
        channels: vec![ChannelPolicy {
            channel_id: 1,
            ..Default::default()
        }],
        ..Default::default()
    };
    let authority = Arc::new(StaticRoleAuthority::new(policy));

    let mut cfg = Config::default();
    cfg.tls_enabled = true;
    cfg.quic_enabled = true;
    cfg.tcp_addr = "127.0.0.1:0".to_owned();
    cfg.quic_addr = "127.0.0.1:0".to_owned();
    cfg.file_root = file_root.to_string_lossy().into_owned();
    cfg.max_clients = 32;
    cfg.client_timeout_seconds = 60;

    let server = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&state)),
            broadcast: Some(broadcaster.clone()),
            auth: Some(Arc::clone(&auth_store) as Arc<dyn AuthBackend>),
            voice: Some(Arc::new(WebRtcVoiceBackend::new(Arc::clone(&voice)))),
            authority: Some(Arc::clone(&authority) as Arc<dyn RoleAuthorityBackend>),
            chat_key_sealer: Some(Arc::clone(&chat_keys) as Arc<dyn noxa_server::ChatKeySealer>),
            extension_dispatcher: Some(composite),
            olm_admission_enabled: true,
            media_e2ee: true,
            ..Default::default()
        },
    );
    server.use_tls_material(clone_cert(&tls_cert), tls_fp.clone());
    media_ext.install_voice_handlers(&server);
    reconcile_hooks.bind_server(&server);

    // Start TCP + QUIC listeners on ephemeral ports.
    let srv_tcp = Arc::clone(&server);
    let tcp_task = tokio::spawn(async move {
        srv_tcp.start().await.expect("tcp server clean exit");
    });
    tokio::time::timeout(Duration::from_secs(5), server.wait_started())
        .await
        .expect("server started");

    let (quic_ready_tx, quic_ready_rx) = tokio::sync::oneshot::channel();
    let srv_quic = Arc::clone(&server);
    let quic_task = tokio::spawn(async move {
        srv_quic
            .run_quic_listener("127.0.0.1:0", &tls_cert, Some(quic_ready_tx))
            .await
            .expect("quic server clean exit");
    });
    let quic_addr = tokio::time::timeout(Duration::from_secs(5), quic_ready_rx)
        .await
        .expect("quic ready timeout")
        .expect("bound QUIC SocketAddr");

    // 2. Connect 3 real QUIC clients (Alice, Bob, Charlie) & publish E2EE keys.
    let mut alice =
        QuicTestClient::connect_and_auth(quic_addr, &tls_fp, "Alice", &auth_store, 1).await;
    let mut bob = QuicTestClient::connect_and_auth(quic_addr, &tls_fp, "Bob", &auth_store, 2).await;
    let mut charlie =
        QuicTestClient::connect_and_auth(quic_addr, &tls_fp, "Charlie", &auth_store, 3).await;

    // 3. Signed E2EE Key Directory Exchange across all 3 peers.
    for (peer_uid, expected_x25519) in [
        (bob.unique_id.as_str(), &bob.x25519_pub),
        (charlie.unique_id.as_str(), &charlie.x25519_pub),
    ] {
        alice
            .send(
                MSG_KEY_REQUEST,
                &KeyRequest {
                    unique_id: peer_uid.to_owned(),
                    devices: false,
                },
            )
            .await;
        let kr_frame = alice
            .recv_matching(Duration::from_secs(5), |f| {
                f.msg_type == MSG_KEY_RESPONSE.raw()
            })
            .await;
        let kr: KeyResponse = decode(Some(&kr_frame)).unwrap();
        assert_eq!(kr.unique_id, peer_uid);
        let rec =
            parse_key_record(&kr.public_key, peer_uid).expect("verify peer signed key record");
        assert_eq!(rec.encryption_key.as_slice(), expected_x25519);
        assert_eq!(rec.unique_id, peer_uid);
    }

    // 4. E2EE 1:1 Direct Message (Alice -> Bob): opaque on wire, decrypts only for Bob.
    let dm_secret = "Top-secret E2EE DM from Alice to Bob!";
    let sealed_dm = seal_dm(dm_secret, &bob.x25519_pub, &alice.x25519_priv).unwrap();
    assert!(!sealed_dm.contains("Top-secret"));
    alice
        .send(
            MSG_CHAT_SEND,
            &ChatSend {
                to_client_id: bob.client_id.clone(),
                text: sealed_dm.clone(),
                enc: true,
                ..Default::default()
            },
        )
        .await;
    let dm_frame = bob
        .recv_matching(Duration::from_secs(5), |f| {
            if f.msg_type != MSG_EVENT.raw() {
                return false;
            }
            serde_json::from_slice::<serde_json::Value>(&f.payload)
                .ok()
                .filter(|e| e.get("type").and_then(|v| v.as_str()) == Some("chat"))
                .and_then(|e| serde_json::to_vec(&e["data"]).ok())
                .and_then(|b| decode::<ChatBroadcast>(Some(&Frame::new(0, b))).ok())
                .map(|m| m.direct && m.from_unique_id == alice.unique_id)
                .unwrap_or(false)
        })
        .await;
    let dm_ev: serde_json::Value = serde_json::from_slice(&dm_frame.payload).unwrap();
    let dm_msg: ChatBroadcast = decode(Some(&Frame::new(
        0,
        serde_json::to_vec(&dm_ev["data"]).unwrap(),
    )))
    .unwrap();
    assert!(dm_msg.enc);
    assert_eq!(
        open_dm(&dm_msg.text, &alice.x25519_pub, &bob.x25519_priv).unwrap(),
        dm_secret
    );
    assert!(
        open_dm(&dm_msg.text, &alice.x25519_pub, &charlie.x25519_priv).is_err(),
        "Charlie must NOT decrypt Alice->Bob DM"
    );

    // 5. All 3 clients join voice channel 1 concurrently & receive/unseal ChannelKey.
    for client in [&mut alice, &mut bob, &mut charlie] {
        client
            .send(
                MSG_JOIN_CHANNEL,
                &JoinChannel {
                    channel_id: 1,
                    ..Default::default()
                },
            )
            .await;
    }
    let mut scope_keys = Vec::new();
    for client in [&mut alice, &mut bob, &mut charlie] {
        let ck_frame = client
            .recv_matching(Duration::from_secs(5), |f| {
                if f.msg_type != MSG_CHANNEL_KEY.raw() {
                    return false;
                }
                decode::<ChannelKey>(Some(f))
                    .map(|k| k.channel_id == 1)
                    .unwrap_or(false)
            })
            .await;
        let ck: ChannelKey = decode(Some(&ck_frame)).unwrap();
        let raw = unseal_channel_key(&ck, &client.x25519_pub, &client.x25519_priv)
            .expect("unseal channel 1 key");
        scope_keys.push((ck.key_id, raw));
    }
    assert_eq!(
        scope_keys[0], scope_keys[1],
        "Alice and Bob must share identical channel key"
    );
    assert_eq!(
        scope_keys[1], scope_keys[2],
        "Bob and Charlie must share identical channel key"
    );
    let (ch_key_id, ref ch_key) = scope_keys[0];

    // Channel E2EE chat message sent by Alice -> decrypted by both Bob and Charlie.
    let ch_plain = "Hello Bob and Charlie in encrypted voice channel #1!";
    let ch_cipher = seal_scope(ch_plain, ch_key).unwrap();
    assert!(!ch_cipher.contains("Hello Bob"));
    alice
        .send(
            MSG_CHAT_SEND,
            &ChatSend {
                channel_id: "1".to_owned(),
                text: ch_cipher,
                enc: true,
                key_id: ch_key_id,
                ..Default::default()
            },
        )
        .await;
    for peer in [&mut bob, &mut charlie] {
        let f = peer
            .recv_matching(Duration::from_secs(5), |f| {
                if f.msg_type != MSG_EVENT.raw() {
                    return false;
                }
                serde_json::from_slice::<serde_json::Value>(&f.payload)
                    .ok()
                    .filter(|e| e.get("type").and_then(|v| v.as_str()) == Some("chat"))
                    .and_then(|e| serde_json::to_vec(&e["data"]).ok())
                    .and_then(|b| decode::<ChatBroadcast>(Some(&Frame::new(0, b))).ok())
                    .map(|m| {
                        !m.direct && m.channel_id == "1" && m.from_unique_id == alice.unique_id
                    })
                    .unwrap_or(false)
            })
            .await;
        let ev: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        let cb: ChatBroadcast = decode(Some(&Frame::new(
            0,
            serde_json::to_vec(&ev["data"]).unwrap(),
        )))
        .unwrap();
        assert!(cb.enc);
        assert_eq!(cb.key_id, ch_key_id);
        assert_eq!(open_scope(&cb.text, ch_key).unwrap(), ch_plain);
    }

    // 6. Media E2EE (`noxa-framecrypt`) across 3 simultaneous voice senders + epoch rotation.
    let mut senders = [
        (0x1111_0001u32, FrameEncryptor::new(), [0xA1u8; 32]),
        (0x2222_0002u32, FrameEncryptor::new(), [0xB2u8; 32]),
        (0x3333_0003u32, FrameEncryptor::new(), [0xC3u8; 32]),
    ];
    let opus_sample = [0xFCu8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07];
    for (ssrc, enc, key) in &mut senders {
        // Fail-closed before any media key epoch is activated.
        assert_eq!(
            enc.encrypt_opus(&opus_sample, *ssrc, 960),
            Err(FrameCryptError::NoKey)
        );
        enc.set_key(1, 0, key).unwrap();
        enc.activate(1).unwrap();
        let pkt1 = enc.encrypt_opus(&opus_sample, *ssrc, 960).unwrap();
        // Clear TOC byte preserved; payload encrypted + 16-byte GCM tag + 12-byte IV + len + kid.
        assert_eq!(pkt1[0], opus_sample[0]);
        assert!(pkt1.len() > opus_sample.len() + 28);
        assert_eq!(*pkt1.last().unwrap(), 0); // kid = 0

        // Rotate epoch (e.g., after a 4th participant leaves): new key slot kid=1.
        let mut rotated = *key;
        rotated[0] ^= 0xFF;
        enc.set_key(2, 1, &rotated).unwrap();
        enc.activate(2).unwrap();
        let pkt2 = enc.encrypt_opus(&opus_sample, *ssrc, 1920).unwrap();
        assert_eq!(*pkt2.last().unwrap(), 1); // kid = 1
        assert_ne!(pkt1, pkt2);
    }

    // 7. 3-Client Private Group Call (Alice, Bob, Charlie) with full 3-way E2EE mesh signaling!
    let group_id = "33333333-3333-4333-8333-333333333333".to_owned();
    call_store.seed_group(Conversation {
        id: group_id.clone(),
        name: "Trio Call".to_owned(),
        owner: alice.unique_id.clone(),
        revision: 1,
        epoch: 1,
        members: vec![
            ConversationMember {
                unique_id: alice.unique_id.clone(),
                joined_epoch: 1,
                ..Default::default()
            },
            ConversationMember {
                unique_id: bob.unique_id.clone(),
                joined_epoch: 1,
                ..Default::default()
            },
            ConversationMember {
                unique_id: charlie.unique_id.clone(),
                joined_epoch: 1,
                ..Default::default()
            },
        ],
        ..Default::default()
    });

    // Alice starts the 3-party private group call.
    alice
        .send(
            MSG_CALL_REQUEST,
            &CallRequest {
                action: "start".to_owned(),
                conversation_id: group_id.clone(),
                ..Default::default()
            },
        )
        .await;
    let start_frame = alice
        .recv_matching(Duration::from_secs(5), |f| {
            f.msg_type == MSG_CALL_RESULT.raw()
        })
        .await;
    let start_res: CallResult = decode(Some(&start_frame)).unwrap();
    assert_eq!(start_res.action, "start");
    let call = start_res.call.expect("started group call");
    assert_eq!(
        call.participants.len(),
        3,
        "must include all 3 participants"
    );
    let call_id = call.id.clone();

    // Both Bob and Charlie receive ringing `private_call` events and accept.
    for callee in [&mut bob, &mut charlie] {
        let ev_frame = callee
            .recv_matching(Duration::from_secs(5), |f| {
                if f.msg_type != MSG_EVENT.raw() {
                    return false;
                }
                serde_json::from_slice::<serde_json::Value>(&f.payload)
                    .map(|e| e.get("type").and_then(|v| v.as_str()) == Some(EVENT_PRIVATE_CALL))
                    .unwrap_or(false)
            })
            .await;
        let ev: serde_json::Value = serde_json::from_slice(&ev_frame.payload).unwrap();
        let data_bytes = serde_json::to_vec(&ev["data"]).unwrap();
        let ring: CallSession = decode(Some(&Frame::new(0, data_bytes))).unwrap();
        assert_eq!(ring.id, call_id);

        callee
            .send(
                MSG_CALL_REQUEST,
                &CallRequest {
                    action: "accept".to_owned(),
                    id: call_id.clone(),
                    ..Default::default()
                },
            )
            .await;
        let acc_frame = callee
            .recv_matching(Duration::from_secs(5), |f| {
                f.msg_type == MSG_CALL_RESULT.raw()
            })
            .await;
        let acc_res: CallResult = decode(Some(&acc_frame)).unwrap();
        assert_eq!(acc_res.action, "accept");
    }

    // Verify all 3 participants are simultaneously "accepted" on the live call.
    alice
        .send(
            MSG_CALL_REQUEST,
            &CallRequest {
                action: "get".to_owned(),
                id: call_id.clone(),
                ..Default::default()
            },
        )
        .await;
    let get_frame = alice
        .recv_matching(Duration::from_secs(5), |f| {
            f.msg_type == MSG_CALL_RESULT.raw()
        })
        .await;
    let live_call = decode::<CallResult>(Some(&get_frame))
        .unwrap()
        .call
        .unwrap();
    assert_eq!(live_call.ended_at, 0);
    assert_eq!(
        live_call
            .participants
            .iter()
            .filter(|p| p.state == "accepted")
            .count(),
        3,
        "all 3 participants must be accepted simultaneously"
    );

    // Full 3-way mesh E2EE WebRTC SDP signaling:
    // Alice <-> Bob, Alice <-> Charlie, Bob <-> Charlie (6 encrypted directions).
    async fn send_and_verify_e2ee_signal(
        sender: &mut QuicTestClient,
        receiver: &mut QuicTestClient,
        eavesdropper_priv: &[u8; 32],
        call_id: &str,
        kind: &str,
        sdp: &str,
    ) {
        let desc = PrivateCallDescription {
            call_id: call_id.to_owned(),
            from: sender.unique_id.clone(),
            to: receiver.unique_id.clone(),
            kind: kind.to_owned(),
            sdp: sdp.to_owned(),
            ..Default::default()
        };
        let plain = serde_json::to_string(&desc).unwrap();
        let sealed = seal_dm(&plain, &receiver.x25519_pub, &sender.x25519_priv).unwrap();
        assert!(!sealed.contains("v=0"), "SDP must be opaque on the wire");

        sender
            .send(
                MSG_CALL_REQUEST,
                &CallRequest {
                    action: "signal".to_owned(),
                    id: call_id.to_owned(),
                    target: receiver.unique_id.clone(),
                    signal: sealed,
                    ..Default::default()
                },
            )
            .await;
        let ack = sender
            .recv_matching(Duration::from_secs(5), |f| {
                f.msg_type == MSG_CALL_RESULT.raw()
            })
            .await;
        let ack_res: CallResult = decode(Some(&ack)).unwrap();
        assert_eq!(ack_res.action, "signal");

        let sig_ev = receiver
            .recv_matching(Duration::from_secs(5), |f| {
                if f.msg_type != MSG_EVENT.raw() {
                    return false;
                }
                serde_json::from_slice::<serde_json::Value>(&f.payload)
                    .map(|e| {
                        e.get("type").and_then(|v| v.as_str()) == Some(EVENT_PRIVATE_CALL_SIGNAL)
                            && serde_json::to_vec(&e["data"])
                                .ok()
                                .and_then(|b| decode::<CallSignal>(Some(&Frame::new(0, b))).ok())
                                .map(|s| s.call_id == call_id && s.from == sender.unique_id)
                                .unwrap_or(false)
                    })
                    .unwrap_or(false)
            })
            .await;
        let ev: serde_json::Value = serde_json::from_slice(&sig_ev.payload).unwrap();
        let sig_bytes = serde_json::to_vec(&ev["data"]).unwrap();
        let signal: CallSignal = decode(Some(&Frame::new(0, sig_bytes))).unwrap();

        let opened = open_private_call_description(
            &signal,
            &receiver.unique_id,
            &sender.x25519_pub,
            &receiver.x25519_priv,
        )
        .expect("recipient must verify and decrypt E2EE call signal");
        assert_eq!(opened.kind, kind);
        assert_eq!(opened.sdp, sdp);

        // The 3rd peer in the group call must NOT be able to decrypt pairwise signals.
        assert!(
            open_private_call_description(
                &signal,
                &receiver.unique_id,
                &sender.x25519_pub,
                eavesdropper_priv,
            )
            .is_err(),
            "3rd party must not decrypt pairwise E2EE SDP signal"
        );
    }

    let sample_offer =
        "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";
    let sample_answer =
        "v=0\r\no=- 3 4 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n";

    let charlie_priv = charlie.x25519_priv;
    let bob_priv = bob.x25519_priv;
    let alice_priv = alice.x25519_priv;

    send_and_verify_e2ee_signal(
        &mut alice,
        &mut bob,
        &charlie_priv,
        &call_id,
        "offer",
        sample_offer,
    )
    .await;
    send_and_verify_e2ee_signal(
        &mut bob,
        &mut alice,
        &charlie_priv,
        &call_id,
        "answer",
        sample_answer,
    )
    .await;
    send_and_verify_e2ee_signal(
        &mut alice,
        &mut charlie,
        &bob_priv,
        &call_id,
        "offer",
        sample_offer,
    )
    .await;
    send_and_verify_e2ee_signal(
        &mut charlie,
        &mut alice,
        &bob_priv,
        &call_id,
        "answer",
        sample_answer,
    )
    .await;
    send_and_verify_e2ee_signal(
        &mut bob,
        &mut charlie,
        &alice_priv,
        &call_id,
        "offer",
        sample_offer,
    )
    .await;
    send_and_verify_e2ee_signal(
        &mut charlie,
        &mut bob,
        &alice_priv,
        &call_id,
        "answer",
        sample_answer,
    )
    .await;

    // 8. Charlie leaves the 3-party call -> call MUST remain active for Alice & Bob!
    charlie
        .send(
            MSG_CALL_REQUEST,
            &CallRequest {
                action: "leave".to_owned(),
                id: call_id.clone(),
                ..Default::default()
            },
        )
        .await;
    let charlie_leave_frame = charlie
        .recv_matching(Duration::from_secs(5), |f| {
            f.msg_type == MSG_CALL_RESULT.raw()
        })
        .await;
    let after_charlie = decode::<CallResult>(Some(&charlie_leave_frame))
        .unwrap()
        .call
        .unwrap();
    assert_eq!(
        after_charlie.ended_at, 0,
        "3-party group call must continue when 2 participants remain active"
    );
    let accepted_uids: std::collections::HashSet<&str> = after_charlie
        .participants
        .iter()
        .filter(|p| p.state == "accepted")
        .map(|p| p.unique_id.as_str())
        .collect();
    let expected_accepted: std::collections::HashSet<&str> =
        [alice.unique_id.as_str(), bob.unique_id.as_str()]
            .into_iter()
            .collect();
    assert_eq!(
        accepted_uids, expected_accepted,
        "accepted participants after Charlie leaves must be exactly Alice and Bob"
    );
    let charlie_part = after_charlie
        .participant(&charlie.unique_id)
        .expect("Charlie must remain in participant list");
    assert_eq!(charlie_part.state, "left");

    // 9. Bob leaves -> only 1 active participant left, so the call cleanly ends!
    bob.send(
        MSG_CALL_REQUEST,
        &CallRequest {
            action: "leave".to_owned(),
            id: call_id.clone(),
            ..Default::default()
        },
    )
    .await;
    let bob_leave_frame = bob
        .recv_matching(Duration::from_secs(5), |f| {
            f.msg_type == MSG_CALL_RESULT.raw()
        })
        .await;
    let ended = decode::<CallResult>(Some(&bob_leave_frame))
        .unwrap()
        .call
        .unwrap();
    assert_ne!(
        ended.ended_at, 0,
        "group call must end once fewer than 2 participants remain"
    );

    // 10. All 3 clients see the completed call in history.
    for client in [&mut alice, &mut bob, &mut charlie] {
        client
            .send(
                MSG_CALL_REQUEST,
                &CallRequest {
                    action: "history".to_owned(),
                    ..Default::default()
                },
            )
            .await;
        let hf = client
            .recv_matching(Duration::from_secs(5), |f| {
                f.msg_type == MSG_CALL_RESULT.raw()
            })
            .await;
        let hr: CallResult = decode(Some(&hf)).unwrap();
        assert!(
            hr.history
                .iter()
                .any(|c| c.id == call_id && c.ended_at != 0),
            "{} must see ended 3-party group call in history",
            client.nickname
        );
    }

    // Keep unused fields referenced cleanly for diagnostics.
    let _ = (
        &alice.client_id,
        &alice.ed25519_pub_b64,
        &alice.signed_key_record,
    );

    drop(alice);
    drop(bob);
    drop(charlie);
    server.shutdown(Duration::from_secs(3)).await.unwrap();
    tcp_task.await.unwrap();
    quic_task.await.unwrap();
    engine.close();
    broadcaster.close();
    let _ = std::fs::remove_dir_all(&tmp);
}
