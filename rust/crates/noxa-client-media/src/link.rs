//! The sessions' link to a real server connection: `ConnManager` and the
//! ratchet of its tab. A link is bound to the login it was made on.

use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use noxa_client::app::E2eeAppHook;
use noxa_client::e2ee::{
    CallMediaStateCache, DmTrustStore, DmTrustedDevice, MediaKeyFailureLimiter, MediaKeyRequest,
    PeerChangeConfirmer, media_e2ee_status, send_media_key_with,
};
use noxa_client::ratchet::RatchetSessionManager;
use noxa_client::runtime::media_control::{
    check_conn_media_key_target, get_ice_servers, get_media_limits, get_relay_lease,
    send_webrtc_offer,
};
use noxa_client::runtime::private_calls::{
    CallPeerKeyResolver, PrivateCallDescription, open_private_call_description_for_conn,
    private_call_request_on, send_private_call_description, send_private_call_screen_reply,
    session_on,
};
use noxa_client::runtime::{ConnError, ConnManager, SessionSnapshot};
use noxa_netproto::{
    CallSignal, IceCandidate, IceServer, MSG_ICE_CANDIDATE, MSG_WEBRTC_ANSWER, MediaLimits,
    WebRTCAnswer, WebRTCOffer,
};
use tokio::runtime::Handle;

use crate::call::CallLink;
use crate::keys::Identity;
use crate::session::{MediaLink, MediaReason};
use crate::voice::VoiceLink;

const READY_TIMEOUT: Duration = Duration::from_secs(15);
const READY_POLL: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub struct ConnLink {
    cm: Arc<ConnManager>,
    epoch: u64,
    ratchet: Arc<RatchetSessionManager>,
    calls: Arc<CallMediaStateCache>,
    failures: Arc<MediaKeyFailureLimiter>,
}

impl ConnLink {
    /// Binds to the current login of `cm`, whose ratchet is `ratchet`.
    pub fn new(cm: Arc<ConnManager>, ratchet: Arc<RatchetSessionManager>) -> Self {
        Self {
            epoch: cm.current_epoch(),
            cm,
            ratchet,
            calls: Arc::new(CallMediaStateCache::new()),
            failures: Arc::default(),
        }
    }

    fn session(&self) -> Result<SessionSnapshot, String> {
        session_on(&self.cm, self.epoch)
    }
}

impl MediaLink for ConnLink {
    async fn identity(&self) -> Result<Identity, MediaReason> {
        let give_up = Instant::now() + READY_TIMEOUT;
        loop {
            let Ok(session) = self.session() else {
                return Err(MediaReason::Closed);
            };
            let status = media_e2ee_status(
                session.caps.media_e2ee,
                session.keyless,
                &session.unique_id,
                &session.device_id,
                &session.client_id,
                self.ratchet.ratchet_consumer_on(Some(self.epoch)).is_ok(),
            );
            if status.reason.is_empty() {
                return Ok(Identity {
                    client_id: status.client_id,
                    principal: status.principal,
                    device: status.device,
                });
            }
            let reason = MediaReason::parse(&status.reason).unwrap_or(MediaReason::Unavailable);
            // The ratchet starts a moment after the login.
            if reason != MediaReason::SecureUnavailable || Instant::now() >= give_up {
                return Err(reason);
            }
            tokio::time::sleep(READY_POLL).await;
        }
    }

    fn current(&self) -> bool {
        self.cm.is_epoch_active(self.epoch)
    }

    async fn ice_servers(&self) -> Vec<IceServer> {
        if !self.current() {
            return Vec::new();
        }
        let servers = get_ice_servers(&self.cm).await;
        // They may be those of a login that happened meanwhile.
        if self.current() { servers } else { Vec::new() }
    }

    async fn relay_generation(&self) -> Result<u64, String> {
        self.session()?;
        let lease = get_relay_lease(&self.cm).await?;
        self.session()?;
        Ok(lease.generation)
    }

    async fn send_key(&self, request: MediaKeyRequest, wanted: Weak<()>) -> Result<(), String> {
        self.session()?;
        let (link, runtime) = (self.clone(), Handle::current());
        // It may run after another login, so everything in it names our epoch.
        // The ratchet stores its state and waits for the server.
        let sent = tokio::task::spawn_blocking(move || {
            let (result, _) = send_media_key_with(
                &request,
                &link.failures,
                Instant::now(),
                |request| {
                    check_conn_media_key_target(&link.cm, &link.calls, request, |call| {
                        runtime.block_on(private_call_request_on(&link.cm, link.epoch, call))
                    })
                },
                |intent| {
                    let consumer = link.ratchet.ratchet_send_consumer(Some(link.epoch))?;
                    consumer.send_control_while(intent, &wanted)
                },
            );
            result
        });
        let result = sent.await.map_err(|_| "unavailable".to_owned())?;
        match result.state.as_str() {
            "accepted" => Ok(()),
            _ if result.code.is_empty() => Err(result.state),
            _ => Err(result.code),
        }
    }
}

impl VoiceLink for ConnLink {
    async fn offer(&self, offer: WebRTCOffer) -> Result<String, String> {
        // Leaving the channel drops this function. The request then goes on in its own
        // task, which throws the answer away; the next offer waits for that.
        let wanted = Arc::new(());
        let (cm, epoch) = (Arc::clone(&self.cm), self.epoch);
        let still_wanted = Arc::downgrade(&wanted);
        let asked =
            tokio::spawn(async move { send_webrtc_offer(&cm, epoch, &offer, &still_wanted).await });
        asked
            .await
            .map_err(|e| e.to_string())?
            .map_err(server_error)
    }

    async fn answer(&self, sdp: String) -> Result<(), String> {
        let answer = WebRTCAnswer {
            sdp,
            peer: String::new(),
        };
        let sent = self.cm.write_on(self.epoch, MSG_WEBRTC_ANSWER, &answer);
        sent.await.map_err(server_error)
    }

    async fn candidate(&self, candidate: IceCandidate) -> Result<(), String> {
        let sent = self.cm.write_on(self.epoch, MSG_ICE_CANDIDATE, &candidate);
        sent.await.map_err(server_error)
    }

    fn limits(&self) -> MediaLimits {
        get_media_limits(&self.cm)
    }
}

/// The reason of a refusal must survive, see [`MediaReason::parse`].
fn server_error(error: ConnError) -> String {
    match error {
        ConnError::Server(e) => format!("{}: {}", e.code, e.message),
        other => other.to_string(),
    }
}

/// [`ConnLink`] for one private call.
pub struct ConnCallLink<R> {
    link: ConnLink,
    call_id: String,
    keys: Arc<R>,
}

impl<R: CallPeerKeyResolver + 'static> ConnCallLink<R> {
    pub fn new(link: ConnLink, call_id: String, keys: Arc<R>) -> Self {
        Self {
            link,
            call_id,
            keys,
        }
    }
}

impl<R: CallPeerKeyResolver + 'static> MediaLink for ConnCallLink<R> {
    fn identity(&self) -> impl Future<Output = Result<Identity, MediaReason>> + Send {
        self.link.identity()
    }
    fn current(&self) -> bool {
        self.link.current()
    }
    fn ice_servers(&self) -> impl Future<Output = Vec<IceServer>> + Send {
        self.link.ice_servers()
    }
    fn relay_generation(&self) -> impl Future<Output = Result<u64, String>> + Send {
        self.link.relay_generation()
    }
    fn send_key(
        &self,
        request: MediaKeyRequest,
        wanted: Weak<()>,
    ) -> impl Future<Output = Result<(), String>> + Send {
        self.link.send_key(request, wanted)
    }
}

impl<R: CallPeerKeyResolver + 'static> CallLink for ConnCallLink<R> {
    async fn describe(
        &self,
        target: String,
        reply: bool,
        kind: &'static str,
        payload: String,
        peer: Weak<()>,
    ) -> Result<(), String> {
        self.link.session()?;
        let (link, keys, id) = (
            self.link.clone(),
            Arc::clone(&self.keys),
            self.call_id.clone(),
        );
        blocking(move |runtime| {
            runtime.block_on(async {
                let (cm, epoch, keys) = (&link.cm, link.epoch, &*keys);
                if reply {
                    send_private_call_screen_reply(
                        cm, epoch, keys, &id, &target, kind, &payload, &peer,
                    )
                    .await
                } else {
                    let (to, sdp) = (&target, &payload);
                    send_private_call_description(cm, epoch, keys, &id, to, "", kind, sdp, &peer)
                        .await
                }
            })
        })
        .await
    }

    async fn open(&self, signal: CallSignal) -> Result<PrivateCallDescription, String> {
        self.link.session()?;
        let (link, keys) = (self.link.clone(), Arc::clone(&self.keys));
        blocking(move |runtime| {
            runtime.block_on(open_private_call_description_for_conn(
                &link.cm, link.epoch, &*keys, &signal,
            ))
        })
        .await
    }
}

/// Key checks read files and may ask the server from synchronous code.
async fn blocking<T: Send + 'static>(
    run: impl FnOnce(Handle) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let runtime = Handle::current();
    tokio::task::spawn_blocking(move || run(runtime))
        .await
        .map_err(|_| "call signalling failed".to_owned())?
}

/// Resolves call keys through the app's contact pins and device lists. Bound
/// to one login like [`ConnLink`]: a contact pin counts on its server only.
pub struct PinnedCallKeys {
    cm: Arc<ConnManager>,
    epoch: u64,
    contacts: Arc<dyn E2eeAppHook>,
    pins: Arc<DmTrustStore>,
    confirm: Option<PeerChangeConfirmer>,
    runtime: Handle,
}

impl PinnedCallKeys {
    /// Binds to the current login of `cm`, so every call needs its own. Must
    /// be called in the tokio runtime. `confirm` asks the user about a
    /// contact whose identity changed; without it such a call is refused.
    pub fn new(
        cm: Arc<ConnManager>,
        contacts: Arc<dyn E2eeAppHook>,
        pins: Arc<DmTrustStore>,
        confirm: Option<PeerChangeConfirmer>,
    ) -> Self {
        Self {
            epoch: cm.current_epoch(),
            cm,
            contacts,
            pins,
            confirm,
            runtime: Handle::current(),
        }
    }

    /// The resolver is called inside a future, where a runtime cannot be
    /// entered again on the same thread.
    fn wait<T: Send>(&self, future: impl Future<Output = T> + Send) -> Option<T> {
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| self.runtime.block_on(future));
            waiting.join().ok()
        })
    }

    /// Discards what was asked of the server of a later login.
    fn ours<T>(&self, answer: T) -> Result<T, String> {
        session_on(&self.cm, self.epoch).map(|_| answer)
    }
}

impl CallPeerKeyResolver for PinnedCallKeys {
    fn peer_pub_key(&self, uid: &str) -> Option<[u8; 32]> {
        let asked = self
            .contacts
            .lookup_peer_pub_key_on(&self.cm, self.epoch, uid);
        self.ours(self.wait(asked)??).ok()
    }

    fn verify_own_key(
        &self,
        uid: &str,
        encoded: &str,
        own_pub: &[u8; 32],
    ) -> Result<[u8; 32], String> {
        let identity = self.cm.identity()?;
        let addr = session_on(&self.cm, self.epoch)?.addr;
        self.pins
            .verify_message_key(&identity, &addr, uid, encoded, uid, *own_pub)
    }

    fn verify_peer_record(&self, uid: &str, encoded: &str) -> Result<[u8; 32], String> {
        let addr = session_on(&self.cm, self.epoch)?.addr;
        let pin = self.pins.peer_pin_path(&self.cm.identity()?, &addr, uid)?;
        // The devices of the old identity must not vouch for the new one.
        let forget = || self.contacts.forget_dm_devices(&self.cm, uid, "");
        self.pins
            .verify_peer_record_at(uid, encoded, true, &pin, self.confirm.as_ref(), forget)
    }

    fn dm_device_list(&self, uid: &str, force: bool) -> Result<Vec<DmTrustedDevice>, String> {
        let asked = self
            .contacts
            .dm_device_list_on(&self.cm, self.epoch, uid, force);
        let devices = self
            .wait(asked)
            .ok_or_else(|| "device list unavailable".to_owned())??;
        self.ours(devices)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use noxa_client::e2ee::{open_dm, seal_dm, signed_e2e_key_record};
    use noxa_client::identity::Identity as Account;
    use noxa_client::identity_local_data::DeletionFence;
    use noxa_client::ratchet::{
        OwnedStoreLocks, RatchetConfig, RatchetConnectionContext, RatchetError, RatchetSessionHost,
    };
    use noxa_client::runtime::{
        BoxFuture, ConnCapabilities, ConnConfig, DialedStream, TransportKind, read_frame_async,
        write_frame_async,
    };
    use noxa_netproto::{
        AUTHORIZATION_MODEL_ROLES_V1, CallParticipant, CallRequest, CallResult, CallSession,
        MSG_CALL_REQUEST, MSG_CALL_RESULT, MSG_WEBRTC_OFFER, OlmAdmissionRequest,
        OlmDirectoryRequest, OlmDirectoryResult, decode, encode,
    };

    use super::*;

    #[derive(Default)]
    struct Contacts {
        devices: HashMap<String, Vec<DmTrustedDevice>>,
        /// The connection of each lookup.
        asked: std::sync::Mutex<Vec<u64>>,
    }

    impl E2eeAppHook for Contacts {
        fn lookup_peer_pub_key_on<'a>(
            &'a self,
            _: &'a ConnManager,
            epoch: u64,
            _: &'a str,
        ) -> BoxFuture<'a, Option<[u8; 32]>> {
            self.asked.lock().unwrap().push(epoch);
            Box::pin(async { Some([7; 32]) })
        }

        fn dm_device_list_on<'a>(
            &'a self,
            _: &'a ConnManager,
            epoch: u64,
            uid: &'a str,
            _: bool,
        ) -> BoxFuture<'a, Result<Vec<DmTrustedDevice>, String>> {
            self.asked.lock().unwrap().push(epoch);
            Box::pin(async move {
                // Reaching the timer proves that the runtime is usable here.
                tokio::time::sleep(Duration::from_millis(1)).await;
                Ok(self.devices.get(uid).cloned().unwrap_or_default())
            })
        }
    }

    struct NoServer;

    impl RatchetSessionHost for NoServer {
        fn admission_request(
            &self,
            _: u64,
            _: OlmAdmissionRequest,
        ) -> Result<Vec<u8>, RatchetError> {
            Err(RatchetError::uncoded("offline"))
        }
        fn directory_request(
            &self,
            _: u64,
            _: OlmDirectoryRequest,
        ) -> Result<OlmDirectoryResult, RatchetError> {
            Err(RatchetError::uncoded("offline"))
        }
        fn device_key(&self, _: u64, _: &str, _: &str, _: bool) -> Result<[u8; 32], RatchetError> {
            Err(RatchetError::uncoded("offline"))
        }
    }

    fn conn_link(cm: &Arc<ConnManager>) -> ConnLink {
        let ratchet = RatchetSessionManager::new(
            Arc::new(NoServer),
            Arc::new(DeletionFence::new()),
            Arc::new(OwnedStoreLocks::new()),
            true,
            None,
        );
        ConnLink::new(Arc::clone(cm), Arc::new(ratchet))
    }

    fn login(account: &Account, uid: &str) -> (Arc<ConnManager>, tokio::io::DuplexStream) {
        let cm = ConnManager::new(ConnConfig {
            identity: Some(account.clone()),
            heartbeat_interval: Duration::ZERO,
            ..ConnConfig::default()
        });
        let (near, far) = tokio::io::duplex(64 * 1024);
        cm.attach_stream(DialedStream {
            stream: Box::new(near),
            transport: TransportKind::TcpTls,
            remote_addr: None,
        });
        cm.configure_session_for_test(
            "srv:9987",
            "client-a",
            uid,
            "device-a",
            AUTHORIZATION_MODEL_ROLES_V1,
            ConnCapabilities::default(),
        );
        (cm, far)
    }

    /// Answers with `call` and passes on every request.
    async fn call_server(
        mut stream: tokio::io::DuplexStream,
        call: CallSession,
        requests: tokio::sync::mpsc::UnboundedSender<CallRequest>,
    ) {
        while let Ok(frame) = read_frame_async(&mut stream).await {
            if frame.msg_type != MSG_CALL_REQUEST.0 {
                continue;
            }
            let request = decode::<CallRequest>(Some(&frame)).unwrap();
            let _ = requests.send(request.clone());
            let result = CallResult {
                action: request.action,
                call: Some(call.clone()),
                ..CallResult::default()
            };
            let reply = encode(MSG_CALL_RESULT, &result).unwrap();
            write_frame_async(&mut stream, &reply).await.unwrap();
        }
    }

    #[tokio::test]
    async fn call_signals_are_sealed_for_the_pinned_contact_only() {
        let dir = std::env::temp_dir().join(format!("noxa-calllink-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let account = |name| Account::generate(name).unwrap();
        let (a, b, impostor) = (account("a"), account("b"), account("x"));
        let a_uid = a.unique_id().unwrap();
        // Not derived from a key, like an account that linked a new one.
        let b_uid = "b-account".to_owned();
        let call = |key: String, device: &str| CallSession {
            id: "call-1".to_owned(),
            revision: 1,
            key_binding: true,
            participants: vec![
                CallParticipant {
                    unique_id: a_uid.clone(),
                    client_id: "client-a".to_owned(),
                    state: "accepted".to_owned(),
                    public_key: signed_e2e_key_record(&a, &a_uid).unwrap(),
                    device_id: "device-a".to_owned(),
                },
                CallParticipant {
                    unique_id: b_uid.clone(),
                    client_id: "client-b".to_owned(),
                    state: "accepted".to_owned(),
                    public_key: key,
                    device_id: device.to_owned(),
                },
            ],
            ..CallSession::default()
        };
        let pins = Arc::new(DmTrustStore::new(&dir, Arc::new(DeletionFence::new())));
        let asked = Arc::new(AtomicBool::new(false));
        let mut result = Vec::new();
        let record = |key: &Account| signed_e2e_key_record(key, &b_uid).unwrap();
        let bare = |key: &Account| BASE64.encode(key.x25519_public().unwrap());
        // b answers, then others in b's name; at last b's phone, and one that
        // b never linked.
        for (key, device, confirm) in [
            (record(&b), "computer", false),
            (record(&impostor), "computer", false),
            (record(&impostor), "computer", true),
            (bare(&b), "phone", false),
            (bare(&impostor), "phone", false),
        ] {
            let (cm, stream) = login(&a, &a_uid);
            let (requests, mut requested) = tokio::sync::mpsc::unbounded_channel();
            tokio::spawn(call_server(stream, call(key, device), requests));
            let contacts = Arc::new(Contacts {
                devices: HashMap::from([(
                    b_uid.clone(),
                    vec![DmTrustedDevice {
                        device_id: "phone".to_owned(),
                        kind: String::new(),
                        x25519: b.x25519_public().unwrap(),
                        signing: [0; 32],
                        first: false,
                    }],
                )]),
                ..Contacts::default()
            });
            let asked = Arc::clone(&asked);
            let ask: PeerChangeConfirmer = Arc::new(move |_, _, _, _| {
                asked.store(true, Ordering::SeqCst);
                false
            });
            let keys = PinnedCallKeys::new(
                Arc::clone(&cm),
                contacts,
                Arc::clone(&pins),
                confirm.then_some(ask),
            );
            let link = ConnCallLink::new(conn_link(&cm), "call-1".to_owned(), Arc::new(keys));
            let sdp = "v=0\r\na=fingerprint:sha-256 01:02\r\n".to_owned();
            let peer = Arc::new(());
            let to = Arc::downgrade(&peer);
            let sent = link.describe(b_uid.clone(), false, "offer", sdp, to).await;
            let signal = std::iter::from_fn(|| requested.try_recv().ok())
                .find(|request| request.action == "signal");
            if sent.is_ok() {
                let body = signal.unwrap().signal;
                let a_pub = a.x25519_public().unwrap();
                let (_, b_priv) = b.x25519().unwrap();
                assert!(open_dm(&body, &a_pub, &b_priv).unwrap().contains("01:02"));
                // And the way back.
                let answer = PrivateCallDescription {
                    call_id: "call-1".to_owned(),
                    from: b_uid.clone(),
                    to: a_uid.clone(),
                    kind: "answer".to_owned(),
                    sdp: "v=0\r\na=fingerprint:sha-256 03:04\r\n".to_owned(),
                    ..PrivateCallDescription::default()
                };
                let text = serde_json::to_string(&answer).unwrap();
                let by = |who: &Account| CallSignal {
                    call_id: "call-1".to_owned(),
                    from: b_uid.clone(),
                    to: a_uid.clone(),
                    body: seal_dm(&text, &a_pub, &who.x25519().unwrap().1).unwrap(),
                };
                assert_eq!(link.open(by(&b)).await.unwrap(), answer);
                assert!(link.open(by(&impostor)).await.is_err());
                // A new login is another connection.
                cm.close_now();
                assert!(!link.current());
                assert!(link.open(by(&b)).await.is_err());
            } else {
                assert!(signal.is_none(), "nothing may be sent");
            }
            result.push(sent.is_ok());
        }
        assert_eq!(result, [true, false, false, true, false]);
        assert!(asked.load(Ordering::SeqCst));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The participant leaves while the key is looked up.
    #[tokio::test]
    async fn a_description_ends_with_its_connection_also_on_its_way() {
        let dir = std::env::temp_dir().join(format!("noxa-gone-{}", std::process::id()));
        let (a, b) = (
            Account::generate("a").unwrap(),
            Account::generate("b").unwrap(),
        );
        let (a_uid, b_uid) = (a.unique_id().unwrap(), b.unique_id().unwrap());
        let person = |who: &Account, uid: &str, name: &str| CallParticipant {
            unique_id: uid.to_owned(),
            client_id: format!("client-{name}"),
            state: "accepted".to_owned(),
            public_key: signed_e2e_key_record(who, uid).unwrap(),
            device_id: format!("device-{name}"),
        };
        let call = CallSession {
            id: "call-1".to_owned(),
            revision: 1,
            key_binding: true,
            participants: vec![person(&a, &a_uid, "a"), person(&b, &b_uid, "b")],
            ..CallSession::default()
        };
        for leaves in [false, true] {
            let (cm, stream) = login(&a, &a_uid);
            let pins = Arc::new(DmTrustStore::new(&dir, Arc::new(DeletionFence::new())));
            let contacts = Arc::new(Contacts::default());
            let keys = PinnedCallKeys::new(Arc::clone(&cm), contacts, pins, None);
            let link = ConnCallLink::new(conn_link(&cm), "call-1".to_owned(), Arc::new(keys));
            let mut peer = Some(Arc::new(()));
            let to = Arc::downgrade(peer.as_ref().unwrap());
            let (asked, mut requested) = tokio::sync::mpsc::unbounded_channel();
            let (near, far) = tokio::io::duplex(64 * 1024);
            tokio::spawn(call_server(far, call.clone(), asked));
            // Everything the server says passes through here.
            let relay = tokio::spawn(async move {
                let ((mut from_us, mut to_us), (mut answers, mut server)) =
                    (tokio::io::split(stream), tokio::io::split(near));
                let first = read_frame_async(&mut from_us).await.unwrap();
                if leaves {
                    peer = None;
                }
                write_frame_async(&mut server, &first).await.unwrap();
                let both = tokio::join!(
                    tokio::io::copy(&mut from_us, &mut server),
                    tokio::io::copy(&mut answers, &mut to_us),
                );
                drop((both, peer));
            });
            let sdp = "v=0\r\n".to_owned();
            let sent = link.describe(b_uid.clone(), false, "offer", sdp, to).await;
            assert_eq!(sent.is_err(), leaves, "{sent:?}");
            let all = std::iter::from_fn(|| requested.try_recv().ok());
            let actions: Vec<String> = all.map(|r| r.action).collect();
            let want: &[&str] = if leaves { &["get"] } else { &["get", "signal"] };
            assert_eq!(actions, want);
            relay.abort();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The secure messaging of one connection manager, over all its logins.
    #[derive(Default)]
    struct Recorder(std::sync::Mutex<Vec<String>>);

    impl Recorder {
        fn note<T>(&self, asked: String) -> Result<T, RatchetError> {
            self.0.lock().unwrap().push(asked);
            Err(RatchetError::uncoded("offline"))
        }
    }

    impl RatchetSessionHost for Recorder {
        fn admission_request(
            &self,
            _: u64,
            request: OlmAdmissionRequest,
        ) -> Result<Vec<u8>, RatchetError> {
            self.note(format!("{request:?}"))
        }
        fn directory_request(
            &self,
            _: u64,
            request: OlmDirectoryRequest,
        ) -> Result<OlmDirectoryResult, RatchetError> {
            self.note(format!("{request:?}"))
        }
        fn device_key(
            &self,
            _: u64,
            who: &str,
            _: &str,
            _: bool,
        ) -> Result<[u8; 32], RatchetError> {
            self.note(who.to_owned())
        }
    }

    #[test]
    fn what_waited_during_a_new_login_never_reaches_that_server() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let dir = std::env::temp_dir().join(format!("noxa-relogin-{}", std::process::id()));
            let (a, b) = (
                Account::generate("a").unwrap(),
                Account::generate("b").unwrap(),
            );
            let (a_uid, b_uid) = (a.unique_id().unwrap(), "b-account".to_owned());
            let person = |who: &Account, uid: &str, name: &str| CallParticipant {
                unique_id: uid.to_owned(),
                client_id: format!("client-{name}"),
                state: "accepted".to_owned(),
                public_key: signed_e2e_key_record(who, uid).unwrap(),
                device_id: format!("device-{name}"),
            };
            let call = CallSession {
                id: "call-1".to_owned(),
                revision: 1,
                key_binding: true,
                participants: vec![person(&a, &a_uid, "a"), person(&b, &b_uid, "b")],
                ..CallSession::default()
            };
            let (requests, mut requested) = tokio::sync::mpsc::unbounded_channel();
            let (cm, first) = login(&a, &a_uid);
            tokio::spawn(call_server(first, call.clone(), requests.clone()));

            let host = Arc::new(Recorder::default());
            let ratchet = Arc::new(RatchetSessionManager::new(
                Arc::clone(&host) as Arc<dyn RatchetSessionHost>,
                Arc::new(DeletionFence::new()),
                Arc::new(OwnedStoreLocks::new()),
                true,
                Some(RatchetConfig {
                    dir: dir.join("ratchet"),
                    poll: Duration::from_secs(60),
                    protection: Some(noxa_e2ee_durable::identity_protection(&[5; 32])),
                    ..RatchetConfig::default()
                }),
            ));
            let secure = |epoch| {
                ratchet.attach_connection(RatchetConnectionContext {
                    conn_id: epoch,
                    epoch,
                    identity: Some(a.clone()),
                    unique_id: a_uid.clone(),
                    device_id: "device-a".to_owned(),
                    fingerprint: "a".repeat(64),
                    keyless: false,
                    supports_olm: true,
                });
                ratchet.start_ratchet(epoch).unwrap();
            };
            secure(cm.current_epoch());
            let pins = Arc::new(DmTrustStore::new(&dir, Arc::new(DeletionFence::new())));
            let old = cm.current_epoch();
            let contacts = Arc::new(Contacts::default());
            let hook = Arc::clone(&contacts) as Arc<dyn E2eeAppHook>;
            let keys = Arc::new(PinnedCallKeys::new(Arc::clone(&cm), hook, pins, None));
            let media = ConnLink::new(Arc::clone(&cm), Arc::clone(&ratchet));
            let link = ConnCallLink::new(media, "call-1".to_owned(), Arc::clone(&keys));

            // Everything passes the first check, then waits for a thread.
            let (release, held) = std::sync::mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || held.recv());
            let key = MediaKeyRequest {
                logical_id: "00000000-0000-4000-8000-000000000001".to_owned(),
                principal: b_uid.clone(),
                device: "device-b".to_owned(),
                kind: noxa_client::e2ee::MEDIA_KEY_CONTROL_KIND.to_owned(),
                scope: noxa_client::e2ee::MediaControlScope {
                    scope_type: "channel-media".to_owned(),
                    id: "5".to_owned(),
                },
                epoch: 1,
                expires_at: i64::MAX / 2,
                data: b"{}".to_vec(),
            };
            let signal = CallSignal {
                call_id: "call-1".to_owned(),
                from: b_uid.clone(),
                to: a_uid.clone(),
                body: "sealed".to_owned(),
            };
            let sdp = "v=0\r\n".to_owned();
            let to = b_uid.clone();
            let peer = Arc::new(());
            let waiting = tokio::spawn(async move {
                tokio::join!(
                    link.send_key(key, Arc::downgrade(&peer)),
                    link.describe(to, false, "offer", sdp, Arc::downgrade(&peer)),
                    link.open(signal)
                )
            });
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(requested.try_recv().is_err());

            // The same account and device on another server, where the same
            // people happen to sit in a channel and a call of the same name.
            let (near, second) = tokio::io::duplex(64 * 1024);
            cm.attach_stream(DialedStream {
                stream: Box::new(near),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            tokio::spawn(call_server(second, call.clone(), requests));
            let member = |name: &str, uid: &str| {
                serde_json::json!({
                    "client_id": format!("client-{name}"), "unique_id": uid,
                    "media_device": format!("device-{name}"), "channel_id": 5,
                })
            };
            let clients = [member("a", &a_uid), member("b", &b_uid)];
            let roster = serde_json::json!({ "root_channels": [{ "clients": clients }] });
            cm.note_roster_snapshot(roster.to_string().as_bytes());
            secure(cm.current_epoch());
            release.send(()).unwrap();

            let (key, described, opened) = waiting.await.unwrap();
            assert!(key.is_err() && described.is_err() && opened.is_err());
            assert!(requested.try_recv().is_err(), "the new server was asked");
            let asked = host.0.lock().unwrap().join("\n");
            assert!(!asked.contains(&b_uid), "a key was on its way: {asked}");
            // Nor does the old call pin a contact for the new server.
            let record = &call.participants[1].public_key;
            assert!(keys.verify_peer_record(&b_uid, record).is_err());
            assert!(!dir.join("dm-identities").exists());
            // Contacts are looked up on the call's own connection only, and an
            // answer counts only there.
            let late = tokio::task::spawn_blocking(move || {
                (
                    keys.peer_pub_key("b-account"),
                    keys.dm_device_list("b-account", true),
                )
            });
            let (key, devices) = late.await.unwrap();
            assert!(key.is_none() && devices.is_err());
            assert_eq!(*contacts.asked.lock().unwrap(), [old, old]);
            ratchet.close();
            let _ = std::fs::remove_dir_all(&dir);
        });
    }

    #[tokio::test]
    async fn leaving_before_the_answer_keeps_the_connection_for_the_next_join() {
        async fn next_offer(far: &mut tokio::io::DuplexStream) -> String {
            let read = tokio::time::timeout(Duration::from_secs(5), read_frame_async(far));
            let frame = read.await.expect("no offer came").unwrap();
            assert_eq!(frame.msg_type, MSG_WEBRTC_OFFER.0);
            decode::<WebRTCOffer>(Some(&frame)).unwrap().sdp
        }
        async fn answer(far: &mut tokio::io::DuplexStream, sdp: &str) {
            let answer = WebRTCAnswer {
                sdp: sdp.to_owned(),
                peer: String::new(),
            };
            let reply = encode(MSG_WEBRTC_ANSWER, &answer).unwrap();
            write_frame_async(far, &reply).await.unwrap();
        }
        let account = Account::generate("a").unwrap();
        let (cm, mut far) = login(&account, "a");
        let offer = |name: &str| {
            let (link, sdp) = (conn_link(&cm), name.to_owned());
            tokio::spawn(async move {
                let offer = WebRTCOffer {
                    sdp,
                    ..WebRTCOffer::default()
                };
                link.offer(offer).await
            })
        };

        let left = offer("left");
        assert_eq!(next_offer(&mut far).await, "left");
        left.abort();
        assert!(left.await.unwrap_err().is_cancelled());
        // This one is over before it was its turn.
        let waiting = offer("waiting");
        tokio::time::sleep(Duration::from_millis(50)).await;
        waiting.abort();
        assert!(waiting.await.unwrap_err().is_cancelled());
        let joined = offer("joined");
        tokio::time::sleep(Duration::from_millis(50)).await;

        answer(&mut far, "late").await;
        assert_eq!(next_offer(&mut far).await, "joined");
        answer(&mut far, "for joined").await;
        assert_eq!(joined.await.unwrap().unwrap(), "for joined");

        // A later login is never asked for an earlier one.
        let old = conn_link(&cm);
        let (near, _second) = tokio::io::duplex(64 * 1024);
        cm.attach_stream(DialedStream {
            stream: Box::new(near),
            transport: TransportKind::TcpTls,
            remote_addr: None,
        });
        assert!(old.offer(WebRTCOffer::default()).await.is_err());
    }

    #[tokio::test]
    async fn an_old_server_or_a_guest_gets_no_media_and_a_refusal_keeps_its_reason() {
        let account = Account::generate("a").unwrap();
        let (cm, mut far) = login(&account, "a");
        let link = conn_link(&cm);
        let set = |uid: &str, media_e2ee| {
            let caps = ConnCapabilities {
                media_e2ee,
                ..ConnCapabilities::default()
            };
            let model = AUTHORIZATION_MODEL_ROLES_V1;
            cm.configure_session_for_test("srv:9987", "client-a", uid, "device-a", model, caps);
        };
        let reason = link.identity().await.unwrap_err();
        assert_eq!(reason, MediaReason::ServerOutdated);
        set("guest:1", true);
        let reason = link.identity().await.unwrap_err();
        assert_eq!(reason, MediaReason::KeylessGuest);

        let server = tokio::spawn(async move {
            let frame = read_frame_async(&mut far).await.unwrap();
            assert_eq!(frame.msg_type, MSG_WEBRTC_OFFER.0);
            let refusal = noxa_netproto::Error {
                code: 409,
                message: "media_e2ee_channel_full".to_owned(),
                origin_type: MSG_WEBRTC_OFFER.0,
                ..noxa_netproto::Error::default()
            };
            let reply = encode(noxa_netproto::MSG_ERROR, &refusal).unwrap();
            write_frame_async(&mut far, &reply).await.unwrap();
            far
        });
        let error = link.offer(WebRTCOffer::default()).await.unwrap_err();
        assert_eq!(MediaReason::parse(&error), Some(MediaReason::ChannelFull));
        drop(server.await.unwrap());
    }
}
