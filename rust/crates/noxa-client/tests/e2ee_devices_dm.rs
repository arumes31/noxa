//! Integration tests for Phase 7 Wave 7C-2: Client E2EE, Media E2EE,
//! Call Media E2EE, Devices, Own & Signed Device Revocations, Olm Directory,
//! and Direct Messaging (binding, changes, context, devices, disappearing,
//! history copy, identity trust).

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use noxa_admission::ControlScope;
use noxa_auth::{
    generate_identity_key_pair, load_private_key, load_public_key, sign_challenge,
    unique_id_from_public_key, verify_challenge,
};
use noxa_client::e2ee::{
    CALL_MEDIA_SCOPE_TYPE, CallMediaStateCache, ContactIdentityChange, DECRYPT_FAILED_TEXT,
    DM_MODE_DOWNGRADED, DeviceLinkKeys, DeviceLinkState, DeviceRevokedEvent, DeviceView,
    DeviceWarning, DmChange, DmDeviceCache, DmDisappearState, DmEntry, DmHistoryContextGuard,
    DmHistoryHost, DmHistoryStore, DmLog, DmPendingChanges, DmTrustStore, DmTrustedDevice,
    E2eeController, E2eeTransport, E2eeTransportError, ERR_CALL_MEDIA_SCOPE, ERR_CALL_MEDIA_TARGET,
    ERR_DEVICE_UNCONFIRMED, ERR_DEVICES_UNSUPPORTED, ERR_DM_CHANGE_NOT_DELIVERED,
    ERR_DM_CHANGE_NOT_OWN, ERR_DM_HISTORY_CONTEXT_CHANGED, ERR_DM_IDENTITY_CHANGED,
    ERR_DM_IDENTITY_SUBSTITUTED, ERR_MEDIA_KEY_SCOPE, ERR_MEDIA_KEY_TARGET, FetchClaim,
    HistoryChunkEnv, KnownDevicesStore, LegacyDmReplay, MAX_ASYNC_DECRYPTS, MEDIA_KEY_CONTROL_KIND,
    MISSING_KEY_TEXT, MediaControlScope, MediaKeyDiag, MediaKeyFailureLimiter, MediaKeyRequest,
    MediaRosterEntry, OlmTrustExpectation, OwnDeviceRevocations, OwnRevocationsStore,
    PUB_KEY_CACHE_CAPACITY, PUB_KEY_CACHE_TTL, PeerConfirmationRegistry, PeerKeyLookup,
    PubKeyCache, REFUSED_KEY_TEXT, REFUSED_PLAIN_TEXT, RequestFailure, RevocationNoticeTracker,
    ScopeDecryptWork, ScopeKeyStore, SignedRevocationPin, SignedRevocationsStore,
    apply_device_revocations, apply_dm_change_entry, apply_ratchet_disappearing_entry,
    build_confirm_device_request, build_decide_device_link_request, build_dm_copies,
    build_history_chunks, build_secure_webrtc_offer, build_signed_revoke_request,
    call_media_target_allowed, check_call_media_key_target, check_media_key_target, connected_host,
    contact_safety_number, device_key_number, device_label, direct_message_ttl, dm_enc_state,
    dm_export_messages, dm_history_apply_change_with, dm_history_key, encrypt_failure,
    generate_keypair, hidden_devices, history_messages_since, is_canonical_uuid,
    is_offered_disappear_option, listed_keys, mark_trusted_devices, mark_unconfirmed_devices,
    media_e2ee_status, media_e2ee_supported, media_key_event_from_control, media_key_status_line,
    normalize_dm_encryption, open_device_copy_with, open_dm, open_file, open_file_limited,
    open_history_chunk, open_scope, own_device_listed, own_direct_message_protocol,
    parse_device_x25519, process_device_event, process_received_dm_change,
    ratchet_body_disappearing, ratchet_chat_body_with, read_dm_pin, record_dm_change,
    reopen_redaction_for_late_edit, same_host, seal_channel_key_anonymous, seal_dm, seal_file,
    seal_scope, sealed_attachment_size_for_plaintext, secretbox_seal, send_media_key_with,
    transferable_legacy_entry, transferable_ratchet_entry, unseal_channel_key,
    valid_claimed_device_keys, verify_dm_devices, verify_olm_bundle_evidence, verify_olm_claim,
    verify_reserved_claim, without_own_revoked_devices, without_pinned_revocations,
};
use noxa_client::ratchet::{RATCHET_PROTOCOL, RatchetControl, RatchetRecord};
use noxa_client::{DeletionFence, Identity};
use noxa_e2ee::{parse_key_record, sign_key_record};
use noxa_netproto::{
    CAPABILITY_MEDIA_E2EE, CallParticipant, CallRequest, CallResult, CallSession, ChannelKey,
    ChatBroadcast, ChatSend, DEVICE_ACTION_ENDORSE, DEVICE_ACTION_HISTORY_PUT,
    DEVICE_ACTION_LINK_CREATE, DEVICE_ACTION_LINK_DECIDE, DEVICE_ACTION_LIST, DEVICE_ACTION_REVOKE,
    DEVICE_EVENT_LINK_CLAIMED, DEVICE_REVOCATION_REASON_USER, DM_ACTION_DELETE, DM_ACTION_EDIT,
    DeviceEvent, DeviceInfo, DeviceRequest, DeviceResult, DeviceRevocation, DmDevice,
    Error as WireError, Frame, HISTORY_PROVENANCE_AUTHENTICATED, KeyResponse, LINK_STATE_APPROVED,
    LINK_STATE_PENDING, MAX_LISTED_REVOCATIONS, MEDIA_E2EE_VERSION, MSG_CHAT_SEND,
    MSG_DEVICE_EVENT, MSG_DEVICE_REQUEST, MSG_DEVICE_RESULT, MSG_KEY_PUBLISH, MSG_KEY_REQUEST,
    MSG_KEY_RESPONSE, MSG_SERVER_RULES, MessageType, ServerRules, WireDecode as _, WireEncode as _,
    decode_history_chunk, device_approval_transcript, device_key_claim_ref,
    device_key_claim_transcript, device_link_binding_transcript, device_revocation_transcript,
    encode as encode_frame, history_chunk_transcript, key_fingerprint,
};
use noxa_olmdir::{Bundle, Key as DirKey, PROTOCOL as OLM_PROTOCOL, VERSION as OLM_VERSION};
use sha2::{Digest as _, Sha256};

fn temp_dir(tag: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let mut dir = std::env::temp_dir();
    dir.push(format!("noxa-w7c2-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn gen_identity(name: &str) -> Identity {
    Identity::generate(name).expect("generate identity")
}

fn signed_record_for(uid: &str, x_pub: [u8; 32], id: &Identity) -> String {
    let priv_bytes = load_private_key(&id.private_key).expect("load private");
    sign_key_record(uid, &x_pub, &priv_bytes[..]).expect("sign key record")
}

// --- Mock E2eeTransport ------------------------------------------------------

type RequestHandler = Box<
    dyn Fn(Option<u64>, MessageType, MessageType, &[u8]) -> Result<Frame, E2eeTransportError>
        + Send
        + Sync,
>;

type ChatSendHandler =
    Box<dyn Fn(Option<u64>, &ChatSend) -> Result<(), E2eeTransportError> + Send + Sync>;

type WrittenFrame = (Option<u64>, MessageType, Vec<u8>);

struct MockTransport {
    conn_id: Mutex<Option<u64>>,
    written: Mutex<Vec<WrittenFrame>>,
    events: Mutex<Vec<(String, String)>>,
    on_request: Mutex<Option<RequestHandler>>,
    on_chat_send: Mutex<Option<ChatSendHandler>>,
}

impl MockTransport {
    fn new(conn_id: Option<u64>) -> Arc<Self> {
        Arc::new(Self {
            conn_id: Mutex::new(conn_id),
            written: Mutex::new(Vec::new()),
            events: Mutex::new(Vec::new()),
            on_request: Mutex::new(None),
            on_chat_send: Mutex::new(None),
        })
    }

    fn set_request_handler(
        &self,
        f: impl Fn(Option<u64>, MessageType, MessageType, &[u8]) -> Result<Frame, E2eeTransportError>
        + Send
        + Sync
        + 'static,
    ) {
        *self
            .on_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(f));
    }

    fn set_chat_send_handler(
        &self,
        f: impl Fn(Option<u64>, &ChatSend) -> Result<(), E2eeTransportError> + Send + Sync + 'static,
    ) {
        *self
            .on_chat_send
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Box::new(f));
    }

    fn events(&self) -> Vec<(String, String)> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn written(&self) -> Vec<(Option<u64>, MessageType, Vec<u8>)> {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl E2eeTransport for MockTransport {
    fn write_frame(
        &self,
        conn_id: Option<u64>,
        msg_type: MessageType,
        payload: Vec<u8>,
    ) -> Result<(), E2eeTransportError> {
        self.written
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((conn_id, msg_type, payload));
        Ok(())
    }

    fn request_frame(
        &self,
        conn_id: Option<u64>,
        req_type: MessageType,
        expect_type: MessageType,
        payload: Vec<u8>,
        _timeout: Duration,
    ) -> Result<Frame, E2eeTransportError> {
        let guard = self
            .on_request
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            Some(handler) => handler(conn_id, req_type, expect_type, &payload),
            None => Err(E2eeTransportError::NotConnected),
        }
    }

    fn send_chat_acknowledged(
        &self,
        conn_id: Option<u64>,
        msg: &ChatSend,
    ) -> Result<(), E2eeTransportError> {
        let guard = self
            .on_chat_send
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match guard.as_ref() {
            Some(handler) => handler(conn_id, msg),
            None => Err(E2eeTransportError::NotConnected),
        }
    }

    fn emit_event(&self, name: &str, payload_json: &str) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((name.to_owned(), payload_json.to_owned()));
    }

    fn current_conn_id(&self) -> Option<u64> {
        *self.conn_id.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn wire_frame<T: noxa_netproto::WireEncode>(msg_type: MessageType, msg: &T) -> Frame {
    encode_frame(msg_type, msg).expect("wire encode")
}

fn make_controller(dir: &PathBuf, id: Identity) -> (Arc<MockTransport>, Arc<E2eeController>) {
    let transport = MockTransport::new(Some(1));
    let fence = Arc::new(DeletionFence::new());
    let trust = Arc::new(DmTrustStore::new(dir, fence));
    let ctrl = Arc::new(E2eeController::new(transport.clone(), trust));
    let uid = id.unique_id().expect("uid");
    ctrl.update_state(|st| {
        st.conn_id = Some(1);
        st.conn_epoch = 1;
        st.tab_id = "tab-1".to_owned();
        st.addr = "chat.example.test:9987".to_owned();
        st.unique_id = uid;
        st.client_id = "c-self".to_owned();
        st.device_id = "dev-desktop".to_owned();
        st.identity = Some(id);
        st.supports_devices = true;
        st.supports_dm_devices = true;
        st.supports_media_e2ee = true;
    });
    (transport, ctrl)
}

// =============================================================================
// 1. Chat E2EE: NaCl box/secretbox, anonymous sealed box, attachments, caches,
//    diagnostics, rules republish, event decryption, and bounded saturation
// =============================================================================

#[test]
fn e2ee_crypto_primitives_attachments_and_anonymous_seal() {
    let (a_pub, a_priv) = generate_keypair().unwrap();
    let (b_pub, b_priv) = generate_keypair().unwrap();

    // Direct message box roundtrip & tamper/low-order rejection.
    let sealed = seal_dm("hello world 🔒", &b_pub, &a_priv).unwrap();
    assert_eq!(open_dm(&sealed, &a_pub, &b_priv).unwrap(), "hello world 🔒");
    assert!(open_dm(&sealed, &b_pub, &b_priv).is_err());
    assert!(seal_dm("low-order", &[0u8; 32], &a_priv).is_err());

    // Scope secretbox roundtrip.
    let scope_key = [42u8; 32];
    let scope_blob = seal_scope("channel message", &scope_key).unwrap();
    assert_eq!(
        open_scope(&scope_blob, &scope_key).unwrap(),
        "channel message"
    );
    assert!(open_scope(&scope_blob, &[43u8; 32]).is_err());

    // Anonymous sealed box for ChannelKey distribution.
    let sealed_key = seal_channel_key_anonymous(&scope_key, &b_pub).unwrap();
    let ck = ChannelKey {
        channel_id: 7,
        key_id: 3,
        sealed_key,
    };
    let unsealed = unseal_channel_key(&ck, &b_pub, &b_priv).expect("unseal");
    assert_eq!(*unsealed, scope_key);
    assert!(unseal_channel_key(&ck, &a_pub, &a_priv).is_none());

    // Chunked AES-256-GCM attachment (> 2 chunks = 140 KiB) + exact size bound.
    let plain = vec![0xABu8; 140 * 1024];
    let sealed_file = seal_file(&plain, &scope_key).unwrap();
    assert_eq!(
        sealed_file.len(),
        sealed_attachment_size_for_plaintext(plain.len())
    );
    assert_eq!(&*open_file(&sealed_file, &scope_key).unwrap(), &plain);
    assert!(open_file_limited(&sealed_file, &scope_key, 1024).is_err());
    let mut tampered = sealed_file.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    assert!(open_file(&tampered, &scope_key).is_err());

    // Legacy raw nonce||secretbox attachment compatibility.
    let nonce = [9u8; 24];
    let mut legacy = nonce.to_vec();
    legacy.extend_from_slice(&secretbox_seal(b"legacy attachment", &nonce, &scope_key));
    assert_eq!(
        &*open_file(&legacy, &scope_key).unwrap(),
        b"legacy attachment"
    );
    assert!(open_file_limited(&legacy, &scope_key, 5).is_err());

    // DM history key derivation is deterministic and bound to X25519 private key.
    let id = gen_identity("hist");
    let k1 = dm_history_key(&id).unwrap();
    let k2 = dm_history_key(&id).unwrap();
    assert_eq!(*k1, *k2);
}

#[test]
fn pub_key_cache_ttl_lru_and_epoch_isolation() {
    let clock = Arc::new(Mutex::new(Instant::now()));
    let clock_ref = Arc::clone(&clock);
    let cache = PubKeyCache::with_clock(Arc::new(move || {
        *clock_ref.lock().unwrap_or_else(PoisonError::into_inner)
    }));

    cache.put("expired", [1u8; 32]);
    *clock.lock().unwrap() += PUB_KEY_CACHE_TTL;
    assert!(cache.get("expired").is_none());

    for i in 0..PUB_KEY_CACHE_CAPACITY {
        cache.put(&format!("peer-{i}"), [i as u8; 32]);
    }
    assert!(cache.get("peer-0").is_some());
    cache.put("newest", [255u8; 32]);
    assert!(cache.get("peer-1").is_none(), "oldest untouched evicted");
    assert!(cache.get("peer-0").is_some(), "recently used kept");

    // Epoch isolation on clear().
    let cache2 = PubKeyCache::new();
    let (old_done, old_epoch) = match cache2.get_or_claim_fetch("peer") {
        FetchClaim::Leader { done, epoch } => (done, epoch),
        _ => panic!("expected leader"),
    };
    cache2.clear();
    assert!(*old_done.0.lock().unwrap(), "clear woke old flight");
    let (_new_done, new_epoch) = match cache2.get_or_claim_fetch("peer") {
        FetchClaim::Leader { done, epoch } => (done, epoch),
        _ => panic!("expected new leader"),
    };
    assert_ne!(old_epoch, new_epoch);
    assert!(!cache2.put_at("peer", [1u8; 32], old_epoch, None));
    assert!(cache2.put_at("peer", [2u8; 32], new_epoch, None));
    cache2.finish_fetch("peer", old_epoch);
    cache2.finish_fetch("peer", new_epoch);
    assert_eq!(cache2.get("peer"), Some([2u8; 32]));
}

#[test]
fn scope_key_store_monotonic_refusal_and_follower_replay() {
    let store = ScopeKeyStore::new();
    store.put(5, 10, [10u8; 32]);
    // Archival older generation never rewinds latest.
    store.put_gen(5, 2, [2u8; 32]);
    let (cur_id, cur_key) = store.current(5).unwrap();
    assert_eq!(cur_id, 10);
    assert_eq!(*cur_key, [10u8; 32]);
    assert_eq!(*store.get(5, 2).unwrap(), [2u8; 32]);

    // Refusal cannot revoke an already-installed generation.
    store.mark_refused(5, &[2, 99]);
    assert!(!store.is_refused(5, 2));
    assert!(store.is_refused(5, 99));

    // Follower queue preserves distinct plaintexts.
    let results = Arc::new(Mutex::new(Vec::new()));
    let r0 = Arc::clone(&results);
    let (leader, queued, epoch, lwork) = store.queue_pull(
        7,
        3,
        ScopeDecryptWork {
            resolve: Box::new(|| "leader plain".to_owned()),
            emit: Box::new(move |t| r0.lock().unwrap().push(format!("leader:{t}"))),
        },
    );
    assert!(leader && queued && lwork.is_some());
    for label in ["one", "two", "three"] {
        let r = Arc::clone(&results);
        let l = label.to_owned();
        let l2 = label.to_owned();
        let (is_l, q, ep, w) = store.queue_pull(
            7,
            3,
            ScopeDecryptWork {
                resolve: Box::new(move || format!("{l} plain")),
                emit: Box::new(move |t| r.lock().unwrap().push(format!("{l2}:{t}"))),
            },
        );
        assert!(!is_l && q && ep == epoch && w.is_none());
    }
    let lw = lwork.unwrap();
    let lt = (lw.resolve)();
    let (followers, still_current) = store.finish_queued_pull(7, 3, epoch);
    assert!(still_current);
    (lw.emit)(lt);
    for f in followers {
        let t = (f.resolve)();
        (f.emit)(t);
    }
    assert_eq!(
        *results.lock().unwrap(),
        vec![
            "leader:leader plain",
            "one:one plain",
            "two:two plain",
            "three:three plain",
        ]
    );
}

#[test]
fn event_decryption_rules_republish_saturation_and_diagnostics() {
    let dir = temp_dir("e2e-events");
    let me = gen_identity("me");
    let peer = gen_identity("peer");
    let peer_uid = peer.unique_id().unwrap();
    let (peer_pub, _) = peer.x25519().unwrap();
    let peer_rec = signed_record_for(&peer_uid, peer_pub, &peer);
    let (transport, ctrl) = make_controller(&dir, me.clone());

    // Republish key after ServerRules acceptance.
    let pending_frame = wire_frame(
        MSG_SERVER_RULES,
        &ServerRules {
            hash: "abc".to_owned(),
            text: "Be nice".to_owned(),
        },
    );
    ctrl.republish_e2e_key_after_rules(1, 1, &pending_frame)
        .unwrap();
    assert!(transport.written().is_empty());
    let accepted_frame = wire_frame(MSG_SERVER_RULES, &ServerRules::default());
    ctrl.republish_e2e_key_after_rules(1, 1, &accepted_frame)
        .unwrap();
    assert_eq!(transport.written().len(), 1);
    assert_eq!(transport.written()[0].1, MSG_KEY_PUBLISH);

    // Scope chat decryption + plaintext refusal + server-encrypted DM drop.
    let key = [77u8; 32];
    ctrl.scope_keys.put(12, 1, key);
    let ct = seal_scope("secret channel text", &key).unwrap();
    let ev = serde_json::json!({
        "type": "chat",
        "data": { "channel_id": "12", "from": "bob", "text": ct, "enc": true, "key_id": 1 }
    })
    .to_string();
    let out = ctrl.maybe_decrypt_event(&ev).expect("sync decrypt");
    assert!(out.contains("secret channel text"));
    assert!(out.contains("\"enc_verified\":true"));
    assert!(!out.contains("\"key_id\""));

    let plain_ev = serde_json::json!({
        "type": "chat",
        "data": { "channel_id": "12", "from": "bob", "text": "plaintext leak", "enc": false }
    })
    .to_string();
    let refused = ctrl.maybe_decrypt_event(&plain_ev).unwrap();
    assert!(refused.contains(REFUSED_PLAIN_TEXT));
    assert!(!refused.contains("plaintext leak"));

    let downgraded_dm = serde_json::json!({
        "type": "chat",
        "data": { "direct": true, "e2e": false, "enc": true, "key_id": 1, "from": "bob", "text": "bad" }
    })
    .to_string();
    assert!(ctrl.maybe_decrypt_event(&downgraded_dm).is_none());

    // Refused key produces REFUSED_KEY_TEXT, corrupt ciphertext produces DECRYPT_FAILED_TEXT.
    ctrl.scope_keys.mark_refused(12, &[9]);
    let refused_key_ev = serde_json::json!({
        "type": "announcement",
        "data": { "channel_id": 12, "enc": true, "key_id": 9, "text": "xxx", "body_enc": "xxx", "keys": ["k"] }
    })
    .to_string();
    let rk_out = ctrl.maybe_decrypt_event(&refused_key_ev).unwrap();
    assert!(rk_out.contains(REFUSED_KEY_TEXT));
    assert!(!rk_out.contains("body_enc"));
    assert!(!rk_out.contains("\"keys\""));

    let corrupt_ev = serde_json::json!({
        "type": "chat_edited",
        "data": { "channel_id": 12, "enc": true, "key_id": 1, "body": "not-valid-b64!!!" }
    })
    .to_string();
    let ce_out = ctrl.maybe_decrypt_event(&corrupt_ev).unwrap();
    assert!(ce_out.contains(DECRYPT_FAILED_TEXT));

    // Legacy DM replay deduplication.
    let replay = LegacyDmReplay::new();
    let box_b64 = BASE64_STD.encode(b"unique-box-bytes");
    assert!(replay.first(&box_b64));
    assert!(!replay.first(&box_b64));

    // Bounded async decrypt saturation strips ciphertext synchronously.
    let (gate_tx, gate_rx) = std::sync::mpsc::channel::<()>();
    let gate_rx = Arc::new(Mutex::new(gate_rx));
    let started = Arc::new(AtomicUsize::new(0));
    for _ in 0..MAX_ASYNC_DECRYPTS {
        let rx = Arc::clone(&gate_rx);
        let st = Arc::clone(&started);
        assert!(ctrl.start_decrypt("hold", move |_| {
            st.fetch_add(1, Ordering::SeqCst);
            let _ = rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
        }));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while started.load(Ordering::SeqCst) < MAX_ASYNC_DECRYPTS && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
    assert!(!ctrl.start_decrypt("overflow", |_| {}));
    let sat_ev = serde_json::json!({
        "type": "chat",
        "data": { "from": "bob", "text": "attacker-ciphertext", "enc": true, "key_id": 88 }
    })
    .to_string();
    let sat_out = ctrl.maybe_decrypt_event(&sat_ev).expect("saturated sync");
    assert!(sat_out.contains(MISSING_KEY_TEXT));
    assert!(!sat_out.contains("attacker-ciphertext"));
    assert!(!sat_out.contains("\"key_id\""));
    drop(gate_tx);
    let wait_end = Instant::now() + Duration::from_secs(2);
    while ctrl.active_decrypt_count() > 0 && Instant::now() < wait_end {
        thread::sleep(Duration::from_millis(5));
    }

    // Diagnostics & safety number symmetry + QR data URL.
    let req_count = Arc::new(AtomicUsize::new(0));
    let rc = Arc::clone(&req_count);
    let p_uid = peer_uid.clone();
    let p_rec = peer_rec.clone();
    transport.set_request_handler(move |_, req_t, _, _| {
        assert_eq!(req_t, MSG_KEY_REQUEST);
        rc.fetch_add(1, Ordering::SeqCst);
        Ok(wire_frame(
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: p_uid.clone(),
                public_key: p_rec.clone(),
                ..Default::default()
            },
        ))
    });
    let diag = ctrl.e2ee_diagnostics(&peer_uid).unwrap();
    assert!(diag.peer_key_available);
    assert_eq!(diag.safety_number.split(' ').count(), 12);
    assert_eq!(diag.safety_account_digest.len(), 64);
    assert!(diag.safety_qr.starts_with("data:image/png;base64,"));
    let (own_pub, _) = me.x25519().unwrap();
    let my_uid = me.unique_id().unwrap();
    let my_rec = signed_record_for(&my_uid, own_pub, &me);
    let mine = contact_safety_number(&me, &my_uid, &peer_uid, &peer_pub, &peer_rec);
    let theirs = contact_safety_number(&peer, &peer_uid, &my_uid, &own_pub, &my_rec);
    let (number, digest) = mine.clone().unwrap();
    assert_eq!(mine, theirs);
    assert_eq!(diag.safety_number, number);
    assert_eq!(diag.safety_account_digest, hex::encode(digest));

    // The real encryption key signed by the server's own key: that key would be
    // pinned and could add devices, so neither side may see the same number.
    let server = gen_identity("server");
    let forged = signed_record_for(&peer_uid, peer_pub, &server);
    let fooled = contact_safety_number(&me, &my_uid, &peer_uid, &peer_pub, &forged).unwrap();
    assert_ne!(fooled.0, number);
    let forged = signed_record_for(&my_uid, own_pub, &server);
    let fooled = contact_safety_number(&peer, &peer_uid, &my_uid, &own_pub, &forged).unwrap();
    assert_ne!(fooled.0, number);
    // No number for a record of someone else, a damaged one, none, or one that
    // does not vouch for the key in use.
    for record in [&my_rec, &peer_rec[..peer_rec.len() - 8], ""] {
        assert_eq!(
            contact_safety_number(&me, &my_uid, &peer_uid, &peer_pub, record),
            None
        );
    }
    assert_eq!(
        contact_safety_number(&me, &my_uid, &peer_uid, &own_pub, &peer_rec),
        None
    );
    assert_eq!(req_count.load(Ordering::SeqCst), 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn lookup_peer_pub_key_coalesces_and_bounds_retries() {
    let dir = temp_dir("e2e-coalesce");
    let me = gen_identity("me");
    let peer = gen_identity("peer");
    let peer_uid = peer.unique_id().unwrap();
    let (peer_pub, _) = peer.x25519().unwrap();
    let peer_rec = signed_record_for(&peer_uid, peer_pub, &peer);
    let (transport, ctrl) = make_controller(&dir, me);

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&hits);
    let p_uid = peer_uid.clone();
    let p_rec = peer_rec.clone();
    transport.set_request_handler(move |_, _, _, _| {
        hits_c.fetch_add(1, Ordering::SeqCst);
        thread::sleep(Duration::from_millis(30));
        Ok(wire_frame(
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: p_uid.clone(),
                public_key: p_rec.clone(),
                ..Default::default()
            },
        ))
    });

    let mut handles = Vec::new();
    for _ in 0..16 {
        let c = Arc::clone(&ctrl);
        let u = peer_uid.clone();
        handles.push(thread::spawn(move || c.lookup_peer_pub_key(&u)));
    }
    for h in handles {
        let (k, status) = h.join().unwrap();
        assert_eq!(status, PeerKeyLookup::Found);
        assert_eq!(k, peer_pub);
    }
    assert_eq!(hits.load(Ordering::SeqCst), 1, "coalesced into 1 lookup");

    // Persistent RetryAfterMS caps at 3 attempts.
    let retry_hits = Arc::new(AtomicUsize::new(0));
    let rh = Arc::clone(&retry_hits);
    transport.set_request_handler(move |_, _, _, _| {
        rh.fetch_add(1, Ordering::SeqCst);
        Err(E2eeTransportError::Failed(RequestFailure {
            response: WireError {
                code: 2,
                message: "rate limited".to_owned(),
                origin_type: MSG_KEY_REQUEST.raw(),
                retry_after_ms: 1,
                ..Default::default()
            },
        }))
    });
    let (_, status) = ctrl.lookup_peer_pub_key("throttled-peer");
    assert_eq!(status, PeerKeyLookup::Failed);
    assert_eq!(retry_hits.load(Ordering::SeqCst), 3);

    // Absent key vs mismatched UID.
    transport.set_request_handler(move |_, _, _, _| {
        Ok(wire_frame(
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: "no-key-peer".to_owned(),
                public_key: String::new(),
                ..Default::default()
            },
        ))
    });
    assert_eq!(
        ctrl.lookup_peer_pub_key("no-key-peer").1,
        PeerKeyLookup::Absent
    );
    assert_eq!(
        ctrl.lookup_peer_pub_key("wrong-uid").1,
        PeerKeyLookup::Failed
    );

    let _ = fs::remove_dir_all(&dir);
}

// =============================================================================
// 2. Media E2EE & Call Media E2EE
// =============================================================================

#[test]
fn media_e2ee_and_call_media_e2ee_targeting_and_redaction() {
    // Relay only media-key with non-empty data.
    assert!(
        media_key_event_from_control(&RatchetControl {
            kind: "other".to_owned(),
            data: br#"{"x":1}"#.to_vec(),
            ..Default::default()
        })
        .is_none()
    );
    assert!(
        media_key_event_from_control(&RatchetControl {
            kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
            data: Vec::new(),
            ..Default::default()
        })
        .is_none()
    );
    let relayed = media_key_event_from_control(&RatchetControl {
        sender: "u1".to_owned(),
        sender_device: "d1".to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: ControlScope {
            r#type: "channel-media".to_owned(),
            id: "5".to_owned(),
        },
        epoch: 7,
        expires_at: 9,
        data: br#"{"v":1,"keys":{}}"#.to_vec(),
        ..Default::default()
    })
    .expect("relayed media key");
    assert_eq!(relayed.sender, "u1");
    assert_eq!(relayed.scope.id, "5");

    // Media status reasons & capability detection.
    assert_eq!(
        media_e2ee_status(false, false, "m", "d", "c", true).reason,
        "server_outdated"
    );
    assert_eq!(
        media_e2ee_status(true, false, "guest:abc", "d", "c", true).reason,
        "keyless_guest"
    );
    assert_eq!(
        media_e2ee_status(true, false, "m", "", "c", true).reason,
        "no_device"
    );
    assert_eq!(
        media_e2ee_status(true, false, "m", "d", "c", false).reason,
        "secure_unavailable"
    );
    assert!(
        media_e2ee_status(true, false, "m", "d", "c", true)
            .reason
            .is_empty()
    );
    assert!(media_e2ee_supported(&[CAPABILITY_MEDIA_E2EE.to_owned()]));
    assert!(!media_e2ee_supported(&[]));
    assert!(build_secure_webrtc_offer("v=0", vec![], "wrong").is_err());
    assert_eq!(
        build_secure_webrtc_offer("v=0", vec![], MEDIA_E2EE_VERSION)
            .unwrap()
            .media_e2ee,
        MEDIA_E2EE_VERSION
    );

    // Channel roster targeting.
    let mut roster = HashMap::new();
    roster.insert(
        "c-alice".to_owned(),
        MediaRosterEntry {
            channel: 42,
            unique_id: "alice".to_owned(),
            device: "dev-alice".to_owned(),
            status: "online".to_owned(),
        },
    );
    roster.insert(
        "c-bob".to_owned(),
        MediaRosterEntry {
            channel: 42,
            unique_id: "bob".to_owned(),
            device: "dev-bob".to_owned(),
            status: "online".to_owned(),
        },
    );
    roster.insert(
        "c-ghost".to_owned(),
        MediaRosterEntry {
            channel: 42,
            unique_id: "ghost".to_owned(),
            device: "dev-ghost".to_owned(),
            status: "invisible".to_owned(),
        },
    );
    let call_cache = CallMediaStateCache::new();
    let now = Instant::now();
    let valid_req = MediaKeyRequest {
        logical_id: "l1".to_owned(),
        principal: "bob".to_owned(),
        device: "dev-bob".to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: MediaControlScope {
            scope_type: "channel-media".to_owned(),
            id: "42".to_owned(),
        },
        epoch: 1,
        expires_at: 9999,
        data: br#"{"v":1}"#.to_vec(),
    };
    assert!(
        check_media_key_target(
            &valid_req,
            "alice",
            "c-alice",
            "dev-alice",
            &roster,
            &call_cache,
            now,
            |_| unreachable!()
        )
        .is_ok()
    );
    let mut invisible_req = valid_req.clone();
    invisible_req.principal = "ghost".to_owned();
    invisible_req.device = "dev-ghost".to_owned();
    assert_eq!(
        check_media_key_target(
            &invisible_req,
            "alice",
            "c-alice",
            "dev-alice",
            &roster,
            &call_cache,
            now,
            |_| unreachable!()
        )
        .unwrap_err(),
        ERR_MEDIA_KEY_TARGET
    );
    let mut bad_scope = valid_req.clone();
    bad_scope.scope.id = "042".to_owned();
    assert_eq!(
        check_media_key_target(
            &bad_scope,
            "alice",
            "c-alice",
            "dev-alice",
            &roster,
            &call_cache,
            now,
            |_| unreachable!()
        )
        .unwrap_err(),
        ERR_MEDIA_KEY_SCOPE
    );

    // send_media_key_with rejects invalid kind/empty data & rate-limits log codes without leaking keys.
    let limiter = MediaKeyFailureLimiter::new();
    let (res, err) = send_media_key_with(
        &MediaKeyRequest {
            kind: "chat".to_owned(),
            data: b"{}".to_vec(),
            ..Default::default()
        },
        &limiter,
        now,
        |_| Ok(()),
        |_| unreachable!(),
    );
    assert!(err.is_err() && res.code == "invalid");

    let secret = "QkQkQkQkQkQkQkQkQkQkQkQkQkQkQk";
    assert_eq!(
        limiter.record("exhausted", now).as_deref(),
        Some("exhausted")
    );
    assert!(limiter.record("exhausted", now).is_none());
    assert_eq!(
        limiter.record(&format!("{secret}\nline"), now).as_deref(),
        Some("unknown")
    );
    let mut failed = HashMap::new();
    failed.insert("exhausted".to_owned(), 2);
    failed.insert(format!("{secret}="), 1);
    let mut ignored = HashMap::new();
    ignored.insert("stale".to_owned(), 4);
    let line = media_key_status_line(&MediaKeyDiag {
        state: format!("partial\n{secret}"),
        recipients: 3,
        delivered: 1,
        waiting: 1,
        publishers: 2,
        failed,
        ignored,
    });
    assert!(!line.contains(secret));
    assert!(line.contains("recipients=3 delivered=1 waiting=1 publishers=2"));
    assert!(line.contains("exhausted:2"));
    assert!(line.contains("ignored=[stale:4]"));

    // Call media E2EE targeting & canonical UUID + stale-cache refresh.
    let uuid = "8f0a2c1e-4b8d-4d6e-9a51-3c2b1a0f9e77";
    assert!(is_canonical_uuid(uuid));
    assert!(!is_canonical_uuid("8F0A2C1E-4B8D-4D6E-9A51-3C2B1A0F9E77"));
    assert!(!is_canonical_uuid("call-1"));

    let call = CallSession {
        id: uuid.to_owned(),
        participants: vec![
            CallParticipant {
                unique_id: "alice".to_owned(),
                client_id: "c-alice".to_owned(),
                state: "accepted".to_owned(),
                device_id: "dev-alice".to_owned(),
                ..Default::default()
            },
            CallParticipant {
                unique_id: "bob".to_owned(),
                client_id: "c-bob".to_owned(),
                state: "accepted".to_owned(),
                device_id: "dev-bob".to_owned(),
                ..Default::default()
            },
            CallParticipant {
                unique_id: "carol".to_owned(),
                state: "ringing".to_owned(),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    assert!(
        call_media_target_allowed(&call, "alice", "c-alice", "dev-alice", "bob", "dev-bob").is_ok()
    );
    assert_eq!(
        call_media_target_allowed(&call, "alice", "c-alice", "dev-alice", "bob", "dev-bob-2")
            .unwrap_err(),
        ERR_CALL_MEDIA_TARGET
    );
    assert_eq!(
        call_media_target_allowed(&call, "alice", "c-alice", "dev-alice", "carol", "dev-carol")
            .unwrap_err(),
        ERR_CALL_MEDIA_TARGET
    );
    let mut ended = call.clone();
    ended.ended_at = 1;
    assert_eq!(
        call_media_target_allowed(&ended, "alice", "c-alice", "dev-alice", "bob", "dev-bob")
            .unwrap_err(),
        ERR_CALL_MEDIA_SCOPE
    );

    // Cached call where carol was ringing gets refreshed once when carol answers.
    let fetches = AtomicUsize::new(0);
    let call_req_bob = MediaKeyRequest {
        principal: "bob".to_owned(),
        device: "dev-bob".to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: MediaControlScope {
            scope_type: CALL_MEDIA_SCOPE_TYPE.to_owned(),
            id: uuid.to_owned(),
        },
        ..Default::default()
    };
    let mut call_req_carol = call_req_bob.clone();
    call_req_carol.principal = "carol".to_owned();
    call_req_carol.device = "dev-carol".to_owned();

    let mut fetch_fn = |_r: CallRequest| -> Result<CallResult, String> {
        let count = fetches.fetch_add(1, Ordering::SeqCst) + 1;
        let mut c = call.clone();
        if count >= 2 {
            c.participants[2].state = "accepted".to_owned();
            c.participants[2].client_id = "c-carol".to_owned();
            c.participants[2].device_id = "dev-carol".to_owned();
        }
        Ok(CallResult {
            action: "get".to_owned(),
            call: Some(c),
            ..Default::default()
        })
    };
    assert!(
        check_call_media_key_target(
            &call_cache,
            "alice",
            "c-alice",
            "dev-alice",
            &call_req_bob,
            now,
            &mut fetch_fn
        )
        .is_ok()
    );
    assert_eq!(fetches.load(Ordering::SeqCst), 1);
    assert!(
        check_call_media_key_target(
            &call_cache,
            "alice",
            "c-alice",
            "dev-alice",
            &call_req_carol,
            now,
            &mut fetch_fn
        )
        .is_ok()
    );
    assert_eq!(
        fetches.load(Ordering::SeqCst),
        2,
        "stale cache refreshed once"
    );
}

// =============================================================================
// 3. Devices, Own Revocations & Signed Device Revocations
// =============================================================================

#[test]
fn device_linking_sas_approval_binding_and_confirmation() {
    let dir = temp_dir("devices-link");
    let me = gen_identity("desktop");
    let own_uid = me.unique_id().unwrap();
    let (phone_ed, phone_priv) = generate_identity_key_pair().unwrap();
    let (phone_x_raw, _) = generate_keypair().unwrap();
    let phone_x = BASE64_STD.encode(phone_x_raw);
    let secret = vec![7u8; 32];

    let (transport, ctrl) = make_controller(&dir, me.clone());
    let captured_decide: Arc<Mutex<Option<DeviceRequest>>> = Arc::new(Mutex::new(None));
    let cd = Arc::clone(&captured_decide);
    let secret_c = secret.clone();
    transport.set_request_handler(move |_, req_t, _, payload| {
        assert_eq!(req_t, MSG_DEVICE_REQUEST);
        let mut r = DeviceRequest::default();
        r.wire_decode(payload).unwrap();
        match r.action.as_str() {
            DEVICE_ACTION_LINK_CREATE => Ok(wire_frame(
                MSG_DEVICE_RESULT,
                &DeviceResult {
                    action: r.action,
                    link_id: "link-1".to_owned(),
                    secret: secret_c.clone(),
                    code: "K7QM-4XPA".to_owned(),
                    url: "https://chat.example/link#id=evil&k=x&a=0000+0000+0000+0000".to_owned(),
                    expires_at: 9999,
                    state: LINK_STATE_PENDING.to_owned(),
                    ..Default::default()
                },
            )),
            DEVICE_ACTION_LINK_DECIDE => {
                *cd.lock().unwrap() = Some(r.clone());
                Ok(wire_frame(
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: r.action,
                        link_id: r.link_id,
                        state: LINK_STATE_APPROVED.to_owned(),
                        ..Default::default()
                    },
                ))
            }
            _ => Err(E2eeTransportError::NotConnected),
        }
    });

    let link = ctrl.create_device_link().unwrap();
    assert_eq!(link.link_id, "link-1");
    assert_eq!(link.link_host, "chat.example");
    assert_eq!(link.server_host, "chat.example.test");
    assert!(link.host_mismatch);
    assert!(link.qr.starts_with("data:image/png;base64,"));
    // Locally built fragment replaced server-injected fragment.
    let (base, frag) = link.url.split_once('#').unwrap();
    assert_eq!(base, "https://chat.example/link");
    let params: HashMap<String, String> = url::form_urlencoded::parse(frag.as_bytes())
        .into_owned()
        .collect();
    assert_eq!(params.get("id").map(String::as_str), Some("link-1"));
    assert_eq!(
        params.get("k").map(String::as_str),
        Some(URL_SAFE_NO_PAD.encode(&secret).as_str())
    );
    assert_eq!(
        params.get("a").map(String::as_str),
        Some(hex::encode(Sha256::digest(me.public_key.trim())).as_str())
    );

    assert!(same_host("Chat.Example.", "chat.example"));
    assert!(same_host("[::1]", "::1"));
    assert!(!same_host("chat.example", "evil.example"));
    assert_eq!(connected_host("chat.example:9000"), "chat.example");

    // Foreign link & invalid key_claim are dropped.
    let valid_qr_claim = sign_challenge(
        &phone_priv,
        &device_key_claim_transcript("link:link-1", &phone_ed, &phone_x),
    )
    .unwrap()
    .to_vec();
    let foreign_ev = wire_frame(
        MSG_DEVICE_EVENT,
        &DeviceEvent {
            event: DEVICE_EVENT_LINK_CLAIMED.to_owned(),
            link_id: "other-link".to_owned(),
            ed25519_public_key: phone_ed.clone(),
            x25519_public_key: phone_x.clone(),
            key_claim: valid_qr_claim.clone(),
            via: "qr".to_owned(),
            ..Default::default()
        },
    );
    assert!(ctrl.handle_device_event(&foreign_ev).is_none());

    let (other_x_raw, _) = generate_keypair().unwrap();
    let other_x = BASE64_STD.encode(other_x_raw);
    let bad_claim_ev = wire_frame(
        MSG_DEVICE_EVENT,
        &DeviceEvent {
            event: DEVICE_EVENT_LINK_CLAIMED.to_owned(),
            link_id: "link-1".to_owned(),
            ed25519_public_key: phone_ed.clone(),
            x25519_public_key: other_x.clone(),
            key_claim: valid_qr_claim.clone(),
            via: "qr".to_owned(),
            ..Default::default()
        },
    );
    assert!(ctrl.handle_device_event(&bad_claim_ev).is_none());

    // Valid QR and code claims produce the number the new device shows.
    let qr_ev = wire_frame(
        MSG_DEVICE_EVENT,
        &DeviceEvent {
            event: DEVICE_EVENT_LINK_CLAIMED.to_owned(),
            link_id: "link-1".to_owned(),
            ed25519_public_key: phone_ed.clone(),
            x25519_public_key: phone_x.clone(),
            key_claim: valid_qr_claim,
            via: "qr".to_owned(),
            ..Default::default()
        },
    );
    let processed_qr = ctrl.handle_device_event(&qr_ev).expect("qr claim accepted");
    let number = device_key_number(&phone_ed);
    assert_eq!(number.split(' ').count(), 12);
    assert_eq!(processed_qr.view.number, number);
    assert!(!processed_qr.view.second_claim);

    let code_claim = sign_challenge(
        &phone_priv,
        &device_key_claim_transcript("code:K7QM4XPA", &phone_ed, &phone_x),
    )
    .unwrap()
    .to_vec();
    let code_ev = wire_frame(
        MSG_DEVICE_EVENT,
        &DeviceEvent {
            event: DEVICE_EVENT_LINK_CLAIMED.to_owned(),
            link_id: "link-1".to_owned(),
            ed25519_public_key: phone_ed.clone(),
            x25519_public_key: phone_x.clone(),
            key_claim: code_claim,
            via: "code".to_owned(),
            ..Default::default()
        },
    );
    let processed_code = ctrl
        .handle_device_event(&code_ev)
        .expect("code claim accepted");
    assert_eq!(processed_code.view.number, number);

    // Newline smuggling / bad keys rejected.
    assert!(valid_claimed_device_keys(&phone_ed, &phone_x));
    assert!(!valid_claimed_device_keys(
        &phone_ed,
        &format!("{phone_x}\nextra")
    ));
    assert!(!valid_claimed_device_keys(
        &format!("{phone_ed}x"),
        &phone_x
    ));

    // Only the key whose number was compared is signed; two digits are no number.
    for other in ["", "72", &device_key_number(&me.public_key)] {
        assert!(
            ctrl.decide_device_link("link-1", true, &phone_ed, &phone_x, other, None)
                .is_err()
        );
    }
    assert!(captured_decide.lock().unwrap().is_none());

    // Approve signs both approval and TLS server binding.
    let binding = format!("tls-sha256:{}", "ab".repeat(32));
    let res = ctrl
        .decide_device_link("link-1", true, &phone_ed, &phone_x, &number, Some(&binding))
        .unwrap();
    assert_eq!(res.state, LINK_STATE_APPROVED);
    let sent_decide = captured_decide.lock().unwrap().clone().unwrap();
    assert!(
        verify_challenge(
            &me.public_key,
            &device_approval_transcript(&own_uid, "dev-desktop", &phone_ed, &phone_x),
            &sent_decide.signature,
        )
        .is_ok()
    );
    assert_eq!(sent_decide.server_binding, binding);
    assert!(
        verify_challenge(
            &me.public_key,
            &device_link_binding_transcript(&own_uid, "dev-desktop", &phone_ed, &phone_x, &binding),
            &sent_decide.binding_signature,
        )
        .is_ok()
    );
    // Cannot decide the same link twice.
    assert!(
        ctrl.decide_device_link("link-1", true, &phone_ed, &phone_x, &number, None)
            .is_err()
    );

    // A server that knows the link's secret claims it as well, with its own key.
    // The link is given up and neither key can be approved any more.
    let (relay_ed, relay_priv) = generate_identity_key_pair().unwrap();
    let links = DeviceLinkState::new();
    let keys = DeviceLinkKeys {
        secret: secret.clone(),
        code: "K7QM4XPA".to_owned(),
        claimed_ed25519: String::new(),
        claimed_x25519: String::new(),
    };
    links.set_only_link("link-2".to_owned(), keys);
    let claim = |ed: &str, private: &str| {
        let transcript = device_key_claim_transcript("link:link-2", ed, &phone_x);
        let event = DeviceEvent {
            event: DEVICE_EVENT_LINK_CLAIMED.to_owned(),
            link_id: "link-2".to_owned(),
            ed25519_public_key: ed.to_owned(),
            x25519_public_key: phone_x.clone(),
            key_claim: sign_challenge(private, &transcript).unwrap().to_vec(),
            ..Default::default()
        };
        process_device_event(event, &links)
    };
    let first = claim(&phone_ed, &phone_priv).unwrap().view;
    assert_eq!((first.number, first.second_claim), (number.clone(), false));
    let second = claim(&relay_ed, &relay_priv).unwrap().view;
    assert_eq!((second.number, second.second_claim), (String::new(), true));
    assert!(claim(&phone_ed, &phone_priv).is_none());
    for ed in [&phone_ed, &relay_ed] {
        let shown = device_key_number(ed);
        let decided = build_decide_device_link_request(
            &links,
            &own_uid,
            "dev-desktop",
            "link-2",
            true,
            ed,
            &phone_x,
            &shown,
            &me,
            None,
        );
        assert!(decided.is_err());
    }

    // Confirm device requires valid key_claim + matching keys.
    let confirm_claim = sign_challenge(
        &phone_priv,
        &device_key_claim_transcript(&device_key_claim_ref(&own_uid), &phone_ed, &phone_x),
    )
    .unwrap()
    .to_vec();
    let fresh_list = vec![DeviceInfo {
        device_id: "phone-1".to_owned(),
        kind: "web".to_owned(),
        ed25519_public: phone_ed.clone(),
        x25519_public: phone_x.clone(),
        fingerprint: key_fingerprint(&phone_ed),
        key_claim: confirm_claim,
        ..Default::default()
    }];
    let endorse = build_confirm_device_request(
        &own_uid,
        "dev-desktop",
        "phone-1",
        &phone_ed,
        &phone_x,
        &fresh_list,
        &me,
    )
    .unwrap();
    assert_eq!(endorse.action, DEVICE_ACTION_ENDORSE);
    // Changed keys refused.
    assert!(
        build_confirm_device_request(
            &own_uid,
            "dev-desktop",
            "phone-1",
            &phone_ed,
            &other_x,
            &fresh_list,
            &me,
        )
        .is_err()
    );

    // The server marks another device as this one, though with the real key.
    let own = DeviceInfo {
        device_id: "dev-desktop".to_owned(),
        ed25519_public: me.public_key.clone(),
        current: true,
        ..Default::default()
    };
    let own = [own];
    let own_device_listed =
        |own: &[DeviceInfo], id, key| own_device_listed(own, id, key, &me.x25519_public().unwrap());
    assert!(own_device_listed(&own, "dev-desktop", &me.public_key));
    assert!(!own_device_listed(&own, "", &me.public_key));
    assert!(!own_device_listed(&own, "phone-1", &me.public_key));
    assert!(!own_device_listed(&own, "dev-desktop", &phone_ed));
    let mut other_encryption_key = own.clone();
    other_encryption_key[0].x25519_public = other_x.clone();
    assert!(!own_device_listed(
        &other_encryption_key,
        "dev-desktop",
        &me.public_key
    ));

    assert_eq!(device_label(" iPhone 15\u{202e}\n "), "iPhone 15");
    assert_eq!(device_label("12345 1234\u{ff15}"), "••••• •••••");
    assert_eq!(device_label(&"x".repeat(99)).len(), 64);
    assert_eq!(device_label("14682"), "•••••");
    assert_eq!(device_label("Pixel 2024"), "Pixel 2024");
    assert_eq!(device_label("146\u{115f}\u{fe0f}82"), "•••••");

    // mark_unconfirmed_devices flags unconfirmed only when self is trusted.
    let mut views = vec![
        DeviceView {
            info: DeviceInfo {
                device_id: "dev-desktop".to_owned(),
                first_device: true,
                current: true,
                ..Default::default()
            },
            ..Default::default()
        },
        DeviceView {
            info: DeviceInfo {
                device_id: "phone-1".to_owned(),
                ..Default::default()
            },
            ..Default::default()
        },
    ];
    let trusted = vec![DmTrustedDevice {
        device_id: "dev-desktop".to_owned(),
        kind: "desktop".to_owned(),
        x25519: [1u8; 32],
        signing: load_public_key(&me.public_key).unwrap(),
        first: true,
    }];
    mark_unconfirmed_devices(&mut views, "dev-desktop", &trusted);
    assert!(!views[0].needs_confirm);
    assert!(views[1].needs_confirm);
    // The number is the one of the signed key, though the server lists another.
    mark_trusted_devices(&mut views, &trusted);
    assert!(!views[0].trusted && views[0].number.is_empty());
    let signed = DmTrustedDevice {
        device_id: "phone-1".to_owned(),
        first: false,
        ..trusted[0].clone()
    };
    views[1].info.ed25519_public = phone_ed.clone();
    views[1].info.x25519_public = phone_x.clone();
    mark_trusted_devices(&mut views, std::slice::from_ref(&signed));
    assert!(views[1].warning == Some(DeviceWarning::OtherKey) && !views[1].trusted);
    assert_eq!(views[1].number, device_key_number(&me.public_key));
    assert_eq!(
        listed_keys(&views[1].info),
        Some((signed.signing, signed.x25519))
    );

    // Unsupported server returns ERR_DEVICES_UNSUPPORTED.
    ctrl.update_state(|st| st.supports_devices = false);
    assert_eq!(
        ctrl.create_device_link().unwrap_err(),
        ERR_DEVICES_UNSUPPORTED
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn own_and_signed_device_revocations_filter_relisted_keys_and_chain_approvers() {
    let dir = temp_dir("revocations");
    let me = gen_identity("root");
    let own_uid = me.unique_id().unwrap();
    let (own_x, _) = me.x25519().unwrap();
    let own_signing = load_public_key(&me.public_key).unwrap();

    let (phone_ed, phone_priv) = generate_identity_key_pair().unwrap();
    let phone_signing = load_public_key(&phone_ed).unwrap();
    let (phone_x, _) = generate_keypair().unwrap();
    let phone_x_b64 = BASE64_STD.encode(phone_x);

    let (tablet_ed, _) = generate_identity_key_pair().unwrap();
    let tablet_signing = load_public_key(&tablet_ed).unwrap();
    let (tablet_x, _) = generate_keypair().unwrap();
    let tablet_x_b64 = BASE64_STD.encode(tablet_x);

    let phone_approval = sign_challenge(
        &me.private_key,
        &device_approval_transcript(&own_uid, "dev-desktop", &phone_ed, &phone_x_b64),
    )
    .unwrap()
    .to_vec();
    let tablet_approved_by_phone = sign_challenge(
        &phone_priv,
        &device_approval_transcript(&own_uid, "phone", &tablet_ed, &tablet_x_b64),
    )
    .unwrap()
    .to_vec();

    let dm_devices = vec![
        DmDevice {
            device_id: "dev-desktop".to_owned(),
            kind: "desktop".to_owned(),
            ed25519_public: me.public_key.clone(),
            x25519_public: BASE64_STD.encode(own_x),
            first_device: true,
            ..Default::default()
        },
        DmDevice {
            device_id: "phone".to_owned(),
            kind: "web".to_owned(),
            ed25519_public: phone_ed.clone(),
            x25519_public: phone_x_b64.clone(),
            approved_by: "dev-desktop".to_owned(),
            approval_signature: phone_approval.clone(),
            ..Default::default()
        },
        DmDevice {
            device_id: "tablet".to_owned(),
            kind: "web".to_owned(),
            ed25519_public: tablet_ed.clone(),
            x25519_public: tablet_x_b64.clone(),
            approved_by: "phone".to_owned(),
            approval_signature: tablet_approved_by_phone,
            ..Default::default()
        },
    ];

    let (transport, ctrl) = make_controller(&dir, me.clone());
    let dir_devices = Arc::new(Mutex::new(dm_devices.clone()));
    let dir_revocations: Arc<Mutex<Vec<DeviceRevocation>>> = Arc::new(Mutex::new(Vec::new()));
    let dd = Arc::clone(&dir_devices);
    let dr = Arc::clone(&dir_revocations);
    let own_uid_c = own_uid.clone();
    let phone_ed_c = phone_ed.clone();
    let phone_x_c = phone_x_b64.clone();
    let me_ed_c = me.public_key.clone();
    let me_x_c = BASE64_STD.encode(own_x);
    transport.set_request_handler(move |_, req_t, _, payload| match req_t {
        MSG_KEY_REQUEST => Ok(wire_frame(
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: own_uid_c.clone(),
                devices: dd.lock().unwrap().clone(),
                revocations: dr.lock().unwrap().clone(),
                ..Default::default()
            },
        )),
        MSG_DEVICE_REQUEST => {
            let mut r = DeviceRequest::default();
            r.wire_decode(payload).unwrap();
            match r.action.as_str() {
                DEVICE_ACTION_LIST => Ok(wire_frame(
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: r.action,
                        devices: vec![
                            DeviceInfo {
                                device_id: "dev-desktop".to_owned(),
                                first_device: true,
                                current: true,
                                ed25519_public: me_ed_c.clone(),
                                x25519_public: me_x_c.clone(),
                                ..Default::default()
                            },
                            DeviceInfo {
                                device_id: "phone".to_owned(),
                                ed25519_public: phone_ed_c.clone(),
                                x25519_public: phone_x_c.clone(),
                                ..Default::default()
                            },
                        ],
                        ..Default::default()
                    },
                )),
                DEVICE_ACTION_REVOKE => Ok(wire_frame(
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: r.action,
                        ..Default::default()
                    },
                )),
                _ => Err(E2eeTransportError::NotConnected),
            }
        }
        _ => Err(E2eeTransportError::NotConnected),
    });

    // Initially all 3 devices are trusted (root -> phone -> tablet).
    let list = ctrl.dm_device_list(&own_uid, true).unwrap();
    assert_eq!(list.len(), 3);

    // The server lists another key for the phone than the signed one: the
    // revocation names the signed key, else that one would stay valid.
    let listed =
        [("dev-desktop", &me.public_key), ("phone", &tablet_ed)].map(|(id, key)| DeviceInfo {
            device_id: id.to_owned(),
            first_device: id == "dev-desktop",
            ed25519_public: key.clone(),
            x25519_public: phone_x_b64.clone(),
            ..Default::default()
        });
    let signed_phone = list.iter().find(|d| d.device_id == "phone");
    for (verified, named, differs) in [(signed_phone, &phone_ed, true), (None, &tablet_ed, false)] {
        let built = build_signed_revoke_request(
            &own_uid,
            "dev-desktop",
            "phone",
            Some(&listed),
            verified,
            &me,
            100,
        );
        let (req, other) = built.unwrap();
        assert_eq!(other, differs);
        let transcript = device_revocation_transcript(
            &own_uid,
            "dev-desktop",
            "phone",
            named,
            &phone_x_b64,
            100,
            DEVICE_REVOCATION_REASON_USER,
        );
        verify_challenge(&me.public_key, &transcript, &req.signature).unwrap();
    }

    // Revoke phone locally -> phone AND tablet (approved by phone!) are both dropped,
    // AND phone relisted under a new ID "phone-2" is STILL dropped by signing key!
    ctrl.revoke_own_device("phone").unwrap();
    {
        let mut d = dir_devices.lock().unwrap();
        d[1].device_id = "phone-2".to_owned();
    }
    let after = ctrl.dm_device_list(&own_uid, true).unwrap();
    assert_eq!(after.len(), 1);
    assert_eq!(after[0].device_id, "dev-desktop");

    // Signed revocation pinning + first-device preservation + notices baseline.
    let signed_store = SignedRevocationsStore::new();
    let notices = RevocationNoticeTracker::new();
    let rev_sig = sign_challenge(
        &me.private_key,
        &device_revocation_transcript(
            &own_uid,
            "dev-desktop",
            "phone",
            &phone_ed,
            &phone_x_b64,
            100,
            DEVICE_REVOCATION_REASON_USER,
        ),
    )
    .unwrap()
    .to_vec();
    let rev = DeviceRevocation {
        device_id: "phone".to_owned(),
        ed25519_public: phone_ed.clone(),
        x25519_public: phone_x_b64.clone(),
        revoked_at: 100,
        reason: DEVICE_REVOCATION_REASON_USER.to_owned(),
        signer_device_id: "dev-desktop".to_owned(),
        signed_at: 100,
        signature: rev_sig,
    };
    let trusted_all = vec![
        DmTrustedDevice {
            device_id: "dev-desktop".to_owned(),
            kind: "desktop".to_owned(),
            x25519: own_x,
            signing: own_signing,
            first: true,
        },
        DmTrustedDevice {
            device_id: "renamed-phone".to_owned(),
            kind: "web".to_owned(),
            x25519: phone_x,
            signing: phone_signing,
            first: false,
        },
        DmTrustedDevice {
            device_id: "tablet".to_owned(),
            kind: "web".to_owned(),
            x25519: tablet_x,
            signing: tablet_signing,
            first: false,
        },
    ];
    let (filtered, pins, events) = apply_device_revocations(
        &signed_store,
        &notices,
        &ctrl.trust,
        Some(&me),
        "chat.example.test:9987",
        "tab-1",
        &own_uid,
        &trusted_all,
        &[rev],
        None,
    )
    .unwrap();
    assert_eq!(filtered.len(), 2, "renamed-phone dropped by signing key");
    assert!(!pins.is_empty());
    assert_eq!(events.len(), 1);
    assert!(events[0].signed);
    assert_eq!(events[0].device_id, "phone");

    // First device is kept unless self-revoked.
    let fake_root_pin = vec![SignedRevocationPin {
        device_id: "dev-desktop".to_owned(),
        ed25519_public: me.public_key.clone(),
        signer_id: "tablet".to_owned(),
        signed_at: 101,
    }];
    assert_eq!(
        without_pinned_revocations(&trusted_all[..1], &fake_root_pin).len(),
        1
    );
    let self_root_pin = vec![SignedRevocationPin {
        device_id: "dev-desktop".to_owned(),
        ed25519_public: me.public_key.clone(),
        signer_id: "dev-desktop".to_owned(),
        signed_at: 101,
    }];
    assert!(without_pinned_revocations(&trusted_all[..1], &self_root_pin).is_empty());

    // Revocation notice tracker baselines first-list unsigned revocations and caps at MAX_LISTED_REVOCATIONS.
    let tracker = RevocationNoticeTracker::new();
    let old_unsigned = DeviceRevocation {
        device_id: "old".to_owned(),
        revoked_at: 1,
        reason: "admin_reset".to_owned(),
        ..Default::default()
    };
    assert!(
        tracker
            .collect_notices("t", "bob", std::slice::from_ref(&old_unsigned), &[])
            .is_empty()
    );
    let mut overlong: Vec<DeviceRevocation> = (0..MAX_LISTED_REVOCATIONS + 5)
        .map(|i| DeviceRevocation {
            device_id: format!("d{i}"),
            revoked_at: 2,
            reason: "idle".to_owned(),
            ..Default::default()
        })
        .collect();
    overlong[0].device_id = "bad\nid".to_owned();
    let emitted: Vec<DeviceRevokedEvent> = tracker.collect_notices("t", "bob", &overlong, &[]);
    assert_eq!(emitted.len(), MAX_LISTED_REVOCATIONS - 1);

    // without_own_revoked_devices never revokes first device by key.
    let mut own_rev = OwnDeviceRevocations {
        version: 1,
        devices: vec!["other".to_owned()],
        ..Default::default()
    };
    own_rev
        .signing_keys
        .insert("other".to_owned(), own_signing.to_vec());
    assert_eq!(
        without_own_revoked_devices(trusted_all[..1].to_vec(), &own_rev).len(),
        1
    );

    let _ = fs::remove_dir_all(&dir);
}

// =============================================================================
// 4. Olm Directory verification
// =============================================================================

#[test]
fn olm_directory_claim_evidence_and_reserved_claim() {
    let (pub_pem, priv_pem) = generate_identity_key_pair().unwrap();
    let (other_pub_pem, _) = generate_identity_key_pair().unwrap();
    let pub_raw = load_public_key(&pub_pem).unwrap();
    let priv_raw = load_private_key(&priv_pem).unwrap();
    let other_raw = load_public_key(&other_pub_pem).unwrap();

    let (id_x, _) = generate_keypair().unwrap();
    let (otk_x, _) = generate_keypair().unwrap();
    let (root_x, _) = generate_keypair().unwrap();
    let server = format!("tls-sha256:{}", "c".repeat(64));
    let now = 1_750_000_000i64;

    let bundle = Bundle {
        version: OLM_VERSION.to_owned(),
        protocol: OLM_PROTOCOL.to_owned(),
        server: server.clone(),
        principal: "bob".to_owned(),
        device_id: "bob-1".to_owned(),
        account_epoch: 1,
        generation: 1,
        issued_at: now,
        expires_at: now + 3600,
        identity: STANDARD_NO_PAD.encode(id_x),
        signing: STANDARD_NO_PAD.encode(pub_raw),
        one_time_keys: vec![DirKey {
            id: "AAAAAAAAAAE".to_owned(),
            key: STANDARD_NO_PAD.encode(otk_x),
        }],
        signature: Vec::new(),
    }
    .sign(&priv_raw[..])
    .unwrap();

    let current = vec![DmDevice {
        device_id: "bob-1".to_owned(),
        kind: "desktop".to_owned(),
        ed25519_public: pub_pem,
        x25519_public: BASE64_STD.encode(root_x),
        first_device: true,
        ..Default::default()
    }];

    // Valid claim succeeds.
    let key = verify_olm_claim(
        &bundle,
        &server,
        "bob",
        "bob-1",
        &bundle.identity,
        "AAAAAAAAAAE",
        &pub_raw,
        root_x,
        &current,
        now,
    )
    .unwrap();
    assert_eq!(key.id, "AAAAAAAAAAE");

    // Revoked root fails closed.
    let mut revoked_current = current.clone();
    revoked_current[0].revoked_at = now;
    assert!(
        verify_olm_claim(
            &bundle,
            &server,
            "bob",
            "bob-1",
            &bundle.identity,
            "AAAAAAAAAAE",
            &pub_raw,
            root_x,
            &revoked_current,
            now,
        )
        .is_err()
    );

    // Reserved claim & retained bundle evidence.
    let exp = OlmTrustExpectation {
        signing_key: pub_raw.to_vec(),
        server: server.clone(),
        principal: "bob".to_owned(),
        device: "bob-1".to_owned(),
        account_epoch: 1,
        identity: bundle.identity.clone(),
    };
    let until = now + 600;
    assert!(verify_reserved_claim(Some(&bundle), &exp, "AAAAAAAAAAE", until, now).is_ok());
    assert!(verify_olm_bundle_evidence(&bundle, &exp).is_ok());

    // Tamper checks.
    assert!(verify_reserved_claim(None, &exp, "AAAAAAAAAAE", until, now).is_err());
    let mut bad_signer = exp.clone();
    bad_signer.signing_key = other_raw.to_vec();
    assert!(verify_reserved_claim(Some(&bundle), &bad_signer, "AAAAAAAAAAE", until, now).is_err());
    assert!(verify_olm_bundle_evidence(&bundle, &bad_signer).is_err());
    assert!(verify_reserved_claim(Some(&bundle), &exp, "AAAAAAAAAAI", until, now).is_err());
    assert!(verify_reserved_claim(Some(&bundle), &exp, "AAAAAAAAAAE", now - 1, now).is_err());
    assert!(
        verify_reserved_claim(
            Some(&bundle),
            &exp,
            "AAAAAAAAAAE",
            bundle.expires_at + 7200,
            now
        )
        .is_err()
    );
}

// =============================================================================
// 5. DM Identity Trust, Binding, Changes, Context, Devices, Disappearing, Copy
// =============================================================================

#[test]
fn dm_identity_trust_tofu_confirmation_substitution_and_reset() {
    let dir = temp_dir("dm-trust");
    let fence = Arc::new(DeletionFence::new());
    let store = DmTrustStore::new(&dir, fence);
    let me = gen_identity("me");
    let first = gen_identity("peer-v1");
    let second = gen_identity("peer-v2");
    let (pub_x, _) = generate_keypair().unwrap();

    let initial = signed_record_for("peer", pub_x, &first);
    let replacement = signed_record_for("peer", pub_x, &second);
    let target = store
        .peer_pin_path(&me, "trust-test.invalid:9987", "peer")
        .unwrap();

    // First contact pins automatically.
    assert_eq!(
        store
            .verify_peer_record_at("peer", &initial, false, &target, None, || {})
            .unwrap(),
        pub_x
    );
    // Replacement without prompt records pending & fails closed.
    assert_eq!(
        store
            .verify_peer_record_at("peer", &replacement, false, &target, None, || {})
            .unwrap_err(),
        ERR_DM_IDENTITY_CHANGED
    );
    // While pending, even the old identity is blocked.
    assert_eq!(
        store
            .verify_peer_record_at("peer", &initial, false, &target, None, || {})
            .unwrap_err(),
        ERR_DM_IDENTITY_CHANGED
    );

    // Explicit confirmation promotes replacement, retires old, sets ratchet_reset.
    let prompted = Arc::new(AtomicUsize::new(0));
    let p_c = Arc::clone(&prompted);
    let confirmer = Arc::new(move |_srv: &str, uid: &str, old_fp: &str, new_fp: &str| {
        p_c.fetch_add(1, Ordering::SeqCst);
        uid == "peer" && old_fp != new_fp && new_fp.len() == 64
    });
    assert_eq!(
        store
            .verify_peer_record_at(
                "peer",
                &replacement,
                true,
                &target,
                Some(&(confirmer as _)),
                || {}
            )
            .unwrap(),
        pub_x
    );
    assert_eq!(prompted.load(Ordering::SeqCst), 1);

    // Retired key is refused; confirmed key stays usable; same-signer rotation succeeds.
    assert_eq!(
        store
            .verify_peer_record_at("peer", &initial, false, &target, None, || {})
            .unwrap_err(),
        ERR_DM_IDENTITY_CHANGED
    );
    let (rotated_x, _) = generate_keypair().unwrap();
    let rotated = signed_record_for("peer", rotated_x, &second);
    assert_eq!(
        store
            .verify_peer_record_at("peer", &rotated, false, &target, None, || {})
            .unwrap(),
        rotated_x
    );

    // Ratchet reset intent compare-and-clear.
    let token = store
        .ratchet_reset_pending(&me, "trust-test.invalid:9987", "peer")
        .unwrap()
        .expect("reset pending");
    store
        .clear_ratchet_reset(&me, "trust-test.invalid:9987", "peer", "wrong-token")
        .unwrap();
    assert!(
        store
            .ratchet_reset_pending(&me, "trust-test.invalid:9987", "peer")
            .unwrap()
            .is_some()
    );
    store
        .clear_ratchet_reset(&me, "trust-test.invalid:9987", "peer", &token)
        .unwrap();
    assert!(
        store
            .ratchet_reset_pending(&me, "trust-test.invalid:9987", "peer")
            .unwrap()
            .is_none()
    );

    // Key-derived UID refuses substitution with ERR_DM_IDENTITY_SUBSTITUTED and keeps genuine usable.
    let owner = gen_identity("key-owner");
    let key_uid = unique_id_from_public_key(&owner.public_key).unwrap();
    let genuine = signed_record_for(&key_uid, pub_x, &owner);
    let forged = signed_record_for(&key_uid, pub_x, &gen_identity("attacker"));
    let ktarget = store
        .peer_pin_path(&me, "trust-test.invalid:9987", &key_uid)
        .unwrap();
    store
        .verify_peer_record_at(&key_uid, &genuine, false, &ktarget, None, || {})
        .unwrap();
    assert_eq!(
        store
            .verify_peer_record_at(&key_uid, &forged, true, &ktarget, None, || {})
            .unwrap_err(),
        ERR_DM_IDENTITY_SUBSTITUTED
    );
    assert!(
        store
            .verify_peer_record_at(&key_uid, &genuine, false, &ktarget, None, || {})
            .is_ok()
    );

    // Corrupt pin fails closed.
    fs::write(&target.path, b"corrupt").unwrap();
    assert!(read_dm_pin(&target.path).is_err());

    // PeerConfirmationRegistry requires native confirmation to trust.
    let reg = PeerConfirmationRegistry::new();
    let (change, rx) = reg
        .open(ContactIdentityChange {
            server: target.server.clone(),
            contact: "peer".to_owned(),
            old_fingerprint: "a".repeat(64),
            new_fingerprint: "b".repeat(64),
            ..Default::default()
        })
        .expect("registry open");
    assert!(
        reg.answer_with_native_check(&change.request_id, true, None)
            .is_err()
    );
    assert!(!rx.recv_timeout(Duration::from_secs(1)).unwrap());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn dm_binding_retries_only_stale_key_preserving_client_msg_id() {
    let dir = temp_dir("dm-binding");
    let me = gen_identity("me");
    let peer = gen_identity("peer");
    let (old_pub, _) = generate_keypair().unwrap();
    let (new_pub, new_priv) = generate_keypair().unwrap();
    let old_rec = signed_record_for("peer", old_pub, &peer);
    let new_rec = signed_record_for("peer", new_pub, &peer);

    let (transport, ctrl) = make_controller(&dir, me.clone());
    ctrl.update_state(|st| st.supports_dm_devices = false);

    // Pin initial key & cache it.
    let pin_target = ctrl
        .trust
        .peer_pin_path(&me, "chat.example.test:9987", "peer")
        .unwrap();
    ctrl.trust
        .verify_peer_record_at("peer", &old_rec, false, &pin_target, None, || {})
        .unwrap();
    ctrl.pub_keys
        .put_at("peer", old_pub, ctrl.pub_keys.epoch(), Some(&old_rec));

    // Directory returns rotated key signed by same identity.
    let nr = new_rec.clone();
    transport.set_request_handler(move |_, _, _, _| {
        Ok(wire_frame(
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: "peer".to_owned(),
                public_key: nr.clone(),
                ..Default::default()
            },
        ))
    });

    let sent = Arc::new(Mutex::new(Vec::<ChatSend>::new()));
    let s_c = Arc::clone(&sent);
    transport.set_chat_send_handler(move |_, msg| {
        let mut guard = s_c.lock().unwrap();
        guard.push(msg.clone());
        if guard.len() == 1 {
            return Err(E2eeTransportError::Failed(RequestFailure {
                response: WireError {
                    code: 7,
                    message: "stale recipient".to_owned(),
                    origin_type: MSG_CHAT_SEND.raw(),
                    recipient_key_stale: true,
                    ..Default::default()
                },
            }));
        }
        Ok(())
    });

    let initial = ctrl.encrypt_chat("direct", "peer", "retry text").unwrap();
    ctrl.send_chat_with_key_retry(Some(1), &initial, "retry text")
        .unwrap();
    let msgs = sent.lock().unwrap().clone();
    assert_eq!(msgs.len(), 2);
    assert_eq!(msgs[0].client_msg_id, msgs[1].client_msg_id);
    assert_ne!(msgs[0].text, msgs[1].text);
    assert_eq!(msgs[1].recipient_public_key, new_rec);
    let (own_pub, _) = me.x25519().unwrap();
    assert_eq!(
        open_dm(&msgs[1].text, &own_pub, &new_priv).unwrap(),
        "retry text"
    );

    // Prefix formatting helper.
    assert_eq!(encrypt_failure("boom"), "encryption failed: boom");
    assert!(!ERR_DEVICE_UNCONFIRMED.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

struct MockHistoryHost {
    dir: PathBuf,
    state: Mutex<(String, bool, bool, u64, u64, Identity)>,
}

impl DmHistoryHost for MockHistoryHost {
    fn dm_history_dir(&self) -> Result<PathBuf, String> {
        Ok(self.dir.clone())
    }
    fn tab_snapshot(&self, _tab_id: &str) -> (String, bool, bool, u64, u64) {
        let s = self.state.lock().unwrap();
        (s.0.clone(), s.1, s.2, s.3, s.4)
    }
    fn resolve_identity(&self, _tab_id: &str) -> Result<Identity, String> {
        Ok(self.state.lock().unwrap().5.clone())
    }
}

#[test]
fn dm_context_changes_disappearing_and_history_copy() {
    let dir = temp_dir("dm-all");
    let fence = Arc::new(DeletionFence::new());
    let me = gen_identity("me");
    let me_uid = me.unique_id().unwrap();
    let host = MockHistoryHost {
        dir: dir.join("dmhistory"),
        state: Mutex::new(("tab-1".to_owned(), true, true, 1, 1, me.clone())),
    };
    let guard = DmHistoryContextGuard::new(Arc::clone(&fence));

    let ctx = guard.context_for_tab(&host, "tab-1").unwrap();
    guard
        .append_for_context(
            &host,
            &ctx,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: me_uid.clone(),
                from_nickname: "Me".to_owned(),
                body: "hello\nbob".to_owned(),
                sent_at: 1_700_000_000,
                is_self: true,
                client_msg_id: "m1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                ..Default::default()
            },
        )
        .unwrap();

    // Switching activation invalidates the old context.
    host.state.lock().unwrap().3 = 2;
    assert_eq!(
        guard.load_for_context(&host, &ctx, "bob").unwrap_err(),
        ERR_DM_HISTORY_CONTEXT_CHANGED
    );
    let ctx2 = guard.context_for_tab(&host, "tab-1").unwrap();
    let rows = guard.load_for_context(&host, &ctx2, "bob").unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].body, "hello\nbob");

    // Export escapes newline and labels end-to-end encryption.
    let exported = guard.export_for_context(&host, &ctx2, "bob").unwrap();
    assert!(exported.text.contains("[end-to-end encrypted]"));
    assert!(exported.text.contains("hello\\nbob"));

    // Encryption normalization downgrades "server".
    let mut srv_entry = DmEntry {
        enc_verified: true,
        enc_mode: "server".to_owned(),
        ..Default::default()
    };
    normalize_dm_encryption(&mut srv_entry);
    assert!(!srv_entry.enc_verified);
    assert_eq!(srv_entry.enc_mode, DM_MODE_DOWNGRADED);
    assert_eq!(dm_enc_state(&srv_entry), (false, DM_MODE_DOWNGRADED));

    // DM changes: edit, delete finality, pending queue, ownership checks.
    let store =
        DmHistoryStore::for_identity(dir.join("dmhistory"), &me, Arc::clone(&fence)).unwrap();
    let pending = Mutex::new(DmPendingChanges::new());
    let now = Instant::now();
    // Out-of-order edit queued until original lands.
    assert!(
        !dm_history_apply_change_with(
            guard.dm_mutex(),
            &pending,
            &store,
            "bob",
            DmChange {
                action: DM_ACTION_EDIT.to_owned(),
                reference: "m-future".to_owned(),
                from: "bob".to_owned(),
                body: "edited before arrival".to_owned(),
                at: 10,
            },
            now
        )
        .unwrap()
    );
    assert_eq!(pending.lock().unwrap().len(), 1);
    store
        .append_locked(
            guard.dm_mutex(),
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: "bob".to_owned(),
                body: "original".to_owned(),
                sent_at: 1_700_000_005,
                client_msg_id: "m-future".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                ..Default::default()
            },
            1_700_000_005,
            now,
        )
        .unwrap();
    let msgs = store.messages("bob").unwrap();
    assert_eq!(msgs[1].body, "edited before arrival");
    assert!(msgs[1].edited);

    // Delete is final (subsequent edit ignored).
    let mut e = msgs[0].clone();
    apply_dm_change_entry(
        &mut e,
        &DmChange {
            action: DM_ACTION_DELETE.to_owned(),
            reference: "m1".to_owned(),
            from: me_uid.clone(),
            body: String::new(),
            at: 20,
        },
    );
    assert!(e.deleted && e.body.is_empty());
    apply_dm_change_entry(
        &mut e,
        &DmChange {
            action: DM_ACTION_EDIT.to_owned(),
            reference: "m1".to_owned(),
            from: me_uid.clone(),
            body: "resurrect".to_owned(),
            at: 21,
        },
    );
    assert!(e.deleted && e.body.is_empty());

    // Own protocol check: peer's message -> NOT_OWN, pending ratchet -> NOT_DELIVERED.
    assert_eq!(
        own_direct_message_protocol(&store, &me_uid, "bob", "m-future").unwrap_err(),
        ERR_DM_CHANGE_NOT_OWN
    );
    store
        .append_locked(
            guard.dm_mutex(),
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: me_uid.clone(),
                body: "pending ratchet".to_owned(),
                sent_at: 1_700_000_010,
                is_self: true,
                client_msg_id: "r1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                protocol: RATCHET_PROTOCOL.to_owned(),
                status: "pending".to_owned(),
                ..Default::default()
            },
            1_700_000_010,
            now,
        )
        .unwrap();
    assert_eq!(
        own_direct_message_protocol(&store, &me_uid, "bob", "r1").unwrap_err(),
        ERR_DM_CHANGE_NOT_DELIVERED
    );

    // Self-device spool echo resolves peer via store.peer_of.
    let echo_broadcast = ChatBroadcast {
        from_unique_id: me_uid.clone(),
        to_unique_id: me_uid.clone(),
        dm_action: DM_ACTION_EDIT.to_owned(),
        ref_client_msg_id: "m1".to_owned(),
        ..Default::default()
    };
    let (ev, _json) =
        process_received_dm_change(&me_uid, &echo_broadcast, "updated text", 50, |p, c| {
            record_dm_change(guard.dm_mutex(), &pending, &store, p, c, now)
        })
        .expect("echo change");
    assert_eq!(ev.peer, "bob");

    // Disappearing messages: options, timer change, display-start, sweep, late-edit reopen.
    assert!(is_offered_disappear_option(300));
    assert!(!is_offered_disappear_option(42));
    let body = ratchet_chat_body_with("hi", 1000.0, 30, None);
    assert_eq!(ratchet_body_disappearing(&body), (30, None, false));

    let mut dlog = DmLog {
        peer: "carol".to_owned(),
        ..Default::default()
    };
    let mut dentry = DmEntry {
        from_unique_id: "carol".to_owned(),
        body: "ephemeral".to_owned(),
        sent_at: 1000,
        client_msg_id: "ep1".to_owned(),
        protocol: RATCHET_PROTOCOL.to_owned(),
        enc_verified: true,
        enc_mode: "e2e".to_owned(),
        ..Default::default()
    };
    let rec = RatchetRecord {
        body: body.clone(),
        sent_at: 1000.0,
        is_self: false,
        ..Default::default()
    };
    assert!(apply_ratchet_disappearing_entry(
        &mut dlog,
        &mut dentry,
        &rec,
        1000
    ));
    assert_eq!(dentry.ttl, 30);
    assert_eq!(dentry.expires_at, 0, "received starts on display");
    dlog.messages.push(dentry);
    store.save(dlog).unwrap();

    let disappear = DmDisappearState::new();
    let shown = &store.load("carol").unwrap().messages[0];
    let seen = BTreeSet::from([noxa_client::ratchet::ratchet_semantic_key(
        &shown.from_unique_id,
        &shown.client_msg_id,
    )]);
    let started = disappear
        .start_disappearing_with(guard.dm_mutex(), &store, "carol", &seen, 2000)
        .unwrap();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].expires_at, 2030);

    let mut expired_events = Vec::new();
    disappear.sweep(
        guard.dm_mutex(),
        &store,
        &[],
        false,
        2031,
        now,
        |peer, list| expired_events.push((peer.to_owned(), list.to_vec())),
    );
    assert_eq!(expired_events.len(), 1);
    assert_eq!(expired_events[0].0, "carol");
    let carol_after = store.messages("carol").unwrap();
    assert!(carol_after[0].expired && carol_after[0].deleted && carol_after[0].body.is_empty());
    let mut late = carol_after[0].clone();
    late.redacted = true;
    assert!(reopen_redaction_for_late_edit(&mut late, DM_ACTION_EDIT));
    assert!(!late.redacted);

    // History copy: filters disappearing/pending/downgraded, packs & signs chunks.
    assert!(transferable_legacy_entry(&DmEntry {
        enc_verified: true,
        enc_mode: "e2e".to_owned(),
        ..Default::default()
    }));
    assert!(!transferable_legacy_entry(&DmEntry {
        enc_verified: false,
        enc_mode: DM_MODE_DOWNGRADED.to_owned(),
        ..Default::default()
    }));
    assert!(transferable_ratchet_entry(&DmEntry {
        protocol: RATCHET_PROTOCOL.to_owned(),
        enc_verified: true,
        client_msg_id: "id".to_owned(),
        from_unique_id: "bob".to_owned(),
        body: "ok".to_owned(),
        status: "received".to_owned(),
        ..Default::default()
    }));

    let hist_msgs = history_messages_since(&store, 0, &me_uid);
    // carol's expired message & r1 pending ratchet are excluded; bob's 2 legacy msgs stay.
    assert_eq!(hist_msgs.len(), 2);
    assert!(hist_msgs[0].sent_at >= hist_msgs[1].sent_at);

    let (own_x, own_priv) = me.x25519().unwrap();
    let (target_x, target_priv) = generate_keypair().unwrap();
    let (chunks, kept) = build_history_chunks(
        &hist_msgs,
        &target_x,
        &own_priv,
        HistoryChunkEnv {
            source: "dev-desktop".to_owned(),
            target: "dev-phone".to_owned(),
            transfer: "xfer-1".to_owned(),
            sign: |t: &[u8]| {
                sign_challenge(&me.private_key, t)
                    .map(|s| s.to_vec())
                    .map_err(|e| e.to_string())
            },
        },
    )
    .unwrap();
    assert_eq!(kept, 2);
    assert_eq!(chunks.len(), 1);

    let opened = open_history_chunk(&chunks[0], &own_x, &target_priv).unwrap();
    let (hdr, records_raw) = decode_history_chunk(&opened).unwrap();
    assert_eq!(hdr.source, "dev-desktop");
    assert_eq!(hdr.target, "dev-phone");
    assert_eq!(hdr.seq, 0);
    assert_eq!(hdr.total, 1);
    let tr = history_chunk_transcript(&hdr).unwrap();
    assert!(verify_challenge(&me.public_key, &tr, &hdr.signature).is_ok());
    let decoded_str = std::str::from_utf8(records_raw).unwrap();
    assert!(decoded_str.contains("updated text"));
    assert!(decoded_str.contains("edited before arrival"));

    // A history chunk replayed as a DM device copy is refused!
    let history_replay = ChatBroadcast {
        from_unique_id: me_uid.clone(),
        sender_device_id: "dev-desktop".to_owned(),
        sender_device_key: BASE64_STD.encode(own_x),
        recipient_device_id: "dev-phone".to_owned(),
        text: BASE64_STD.encode(&chunks[0]),
        ..Default::default()
    };
    assert!(
        open_device_copy_with(&history_replay, "dev-phone", &target_priv, |_, _, _| true).is_none()
    );

    // dm_devices helpers: parse_device_x25519 rejects low-order, build_dm_copies prioritizes self.
    assert!(parse_device_x25519(&BASE64_STD.encode([0u8; 32])).is_none());
    let copies = build_dm_copies(
        "multi-device dm",
        &own_priv,
        &[DmTrustedDevice {
            device_id: "peer-1".to_owned(),
            kind: "desktop".to_owned(),
            x25519: target_x,
            signing: [1u8; 32],
            first: true,
        }],
        &[DmTrustedDevice {
            device_id: "self-1".to_owned(),
            kind: "desktop".to_owned(),
            x25519: own_x,
            signing: [2u8; 32],
            first: true,
        }],
        "self-1",
    )
    .unwrap();
    assert_eq!(copies.len(), 2);
    assert_eq!(
        open_dm(&copies[0].text, &own_x, &target_priv).unwrap(),
        "multi-device dm"
    );

    // End-to-end copy_history_to_device emits progress + done events.
    let dir2 = temp_dir("hist-copy-e2e");
    let (t2, ctrl2) = make_controller(&dir2, me.clone());
    let (phone_ed, _) = generate_identity_key_pair().unwrap();
    let phone_x_b64 = BASE64_STD.encode(target_x);
    let phone_sig = sign_challenge(
        &me.private_key,
        &device_approval_transcript(&me_uid, "dev-desktop", &phone_ed, &phone_x_b64),
    )
    .unwrap()
    .to_vec();
    let dir_devs = vec![
        DmDevice {
            device_id: "dev-desktop".to_owned(),
            kind: "desktop".to_owned(),
            ed25519_public: me.public_key.clone(),
            x25519_public: BASE64_STD.encode(own_x),
            first_device: true,
            ..Default::default()
        },
        DmDevice {
            device_id: "dev-phone".to_owned(),
            kind: "web".to_owned(),
            ed25519_public: phone_ed,
            x25519_public: phone_x_b64,
            approved_by: "dev-desktop".to_owned(),
            approval_signature: phone_sig,
            ..Default::default()
        },
    ];
    let mu_uid = me_uid.clone();
    let put_chunks = Arc::new(Mutex::new(VecDeque::new()));
    let pc = Arc::clone(&put_chunks);
    t2.set_request_handler(move |_, req_t, _, payload| match req_t {
        MSG_KEY_REQUEST => Ok(wire_frame(
            MSG_KEY_RESPONSE,
            &KeyResponse {
                unique_id: mu_uid.clone(),
                devices: dir_devs.clone(),
                ..Default::default()
            },
        )),
        MSG_DEVICE_REQUEST => {
            let mut r = DeviceRequest::default();
            r.wire_decode(payload).unwrap();
            assert_eq!(r.action, DEVICE_ACTION_HISTORY_PUT);
            pc.lock().unwrap().push_back(r.history.unwrap());
            Ok(wire_frame(
                MSG_DEVICE_RESULT,
                &DeviceResult {
                    action: r.action,
                    ..Default::default()
                },
            ))
        }
        _ => Err(E2eeTransportError::NotConnected),
    });

    let prog = ctrl2
        .copy_history_to_device(&store, "dev-phone", -1, 1_700_001_000)
        .unwrap();
    assert_eq!(prog.state, "done");
    assert_eq!(prog.sent, 1);
    assert_eq!(prog.messages, 2);
    assert_eq!(put_chunks.lock().unwrap().len(), 1);
    assert!(t2.events().iter().any(|(n, _)| n == "device_history"));

    // DmDeviceCache & verify_dm_devices sanity.
    let cache = DmDeviceCache::new();
    let (_, ep) = cache.get("u", now);
    cache.put("u", vec![], ep, now);
    assert!(cache.get("u", now).0.is_some());
    cache.forget(&["u"]);
    assert!(cache.get("u", now).0.is_none());
    assert!(
        verify_dm_devices("bob", &[0u8; 32], [0u8; 32], &[])
            .unwrap()
            .is_empty()
    );
    assert_eq!(HISTORY_PROVENANCE_AUTHENTICATED, "authenticated");
    assert!(
        dm_export_messages(&[DmEntry {
            from_nickname: "Alice".to_owned(),
            body: "hi".to_owned(),
            sent_at: 100,
            deleted: true,
            ..Default::default()
        }])
        .text
        .contains("(deleted)")
    );
    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn dm_identity_trust_and_history_reject_symlinks() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symlink");
        let fence = Arc::new(DeletionFence::new());
        let trust = DmTrustStore::new(&dir, Arc::clone(&fence));
        let me = gen_identity("me");
        let pin_target = trust
            .peer_pin_path(&me, "sym.invalid:9987", "peer")
            .unwrap();
        let target = dir.join("outside.txt");
        fs::write(&target, b"secret").unwrap();
        fs::create_dir_all(pin_target.path.parent().unwrap()).unwrap();
        symlink(&target, &pin_target.path).unwrap();
        assert!(read_dm_pin(&pin_target.path).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}

// --- Regression tests for Wave 7C-2 review fixes -----------------------------

#[test]
fn regression_dm_append_lock_order_ratchet_skip_and_cleared_tombstones() {
    let dir = temp_dir("reg-dm-append");
    let fence = Arc::new(DeletionFence::new());
    let me = gen_identity("me");
    let store = DmHistoryStore::for_identity(&dir, &me, Arc::clone(&fence)).unwrap();
    let dm_mu = Arc::new(Mutex::new(()));
    let pending = Arc::new(Mutex::new(DmPendingChanges::new()));
    let now = Instant::now();

    // 1. Pending legacy change MUST NOT touch a ratchet entry.
    assert!(
        !dm_history_apply_change_with(
            &dm_mu,
            &pending,
            &store,
            "bob",
            DmChange {
                action: DM_ACTION_DELETE.to_owned(),
                reference: "ratchet-1".to_owned(),
                from: "bob".to_owned(),
                body: String::new(),
                at: 100,
            },
            now,
        )
        .unwrap()
    );
    assert_eq!(pending.lock().unwrap().len(), 1);
    store
        .append_locked(
            &dm_mu,
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: "bob".to_owned(),
                body: "keep ratchet body".to_owned(),
                sent_at: 1_700_000_010,
                client_msg_id: "ratchet-1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                protocol: RATCHET_PROTOCOL.to_owned(),
                ..Default::default()
            },
            1_700_000_010,
            now,
        )
        .unwrap();
    let msgs = store.messages("bob").unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].body, "keep ratchet body");
    assert!(!msgs[0].deleted);
    assert_eq!(
        pending.lock().unwrap().len(),
        1,
        "legacy pending change must not be consumed by a ratchet entry"
    );

    // 2. Clear-history tombstones block replayed past entries and future cleared_keys.
    let far_future = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        + 3600;
    store
        .append_locked(
            &dm_mu,
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: "bob".to_owned(),
                body: "clock ahead msg".to_owned(),
                sent_at: far_future,
                client_msg_id: "ahead-1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                protocol: RATCHET_PROTOCOL.to_owned(),
                ..Default::default()
            },
            far_future,
            now,
        )
        .unwrap();
    store.clear_locked(&dm_mu, "bob").unwrap();
    // Replay old message (sent_at <= cleared_at): MUST be dropped.
    store
        .append_locked(
            &dm_mu,
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: "bob".to_owned(),
                body: "replayed old".to_owned(),
                sent_at: 1_000,
                client_msg_id: "old-1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                ..Default::default()
            },
            1_000,
            now,
        )
        .unwrap();
    // Replay clock-ahead message (in cleared_keys): MUST be dropped.
    store
        .append_locked(
            &dm_mu,
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: "bob".to_owned(),
                body: "replayed ahead".to_owned(),
                sent_at: far_future,
                client_msg_id: "ahead-1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                protocol: RATCHET_PROTOCOL.to_owned(),
                ..Default::default()
            },
            far_future,
            now,
        )
        .unwrap();
    assert!(
        store.messages("bob").unwrap().is_empty(),
        "replayed cleared messages must not reappear"
    );
    // Brand-new message (sent_at: 0) immediately after clear MUST still land.
    store
        .append_locked(
            &dm_mu,
            &pending,
            "bob",
            "Bob",
            DmEntry {
                from_unique_id: "bob".to_owned(),
                body: "brand new".to_owned(),
                sent_at: 0,
                client_msg_id: "fresh-1".to_owned(),
                enc_verified: true,
                enc_mode: "e2e".to_owned(),
                ..Default::default()
            },
            far_future,
            now,
        )
        .unwrap();
    assert_eq!(store.messages("bob").unwrap().len(), 1);

    // 3. Concurrent append_locked + dm_history_apply_change_with never deadlock (consistent lock order).
    let s1 = store.clone();
    let d1 = Arc::clone(&dm_mu);
    let p1 = Arc::clone(&pending);
    let t1 = thread::spawn(move || {
        for i in 0..20 {
            let _ = s1.append_locked(
                &d1,
                &p1,
                "carol",
                "Carol",
                DmEntry {
                    from_unique_id: "carol".to_owned(),
                    body: format!("m-{i}"),
                    sent_at: 0,
                    client_msg_id: format!("c-{i}"),
                    enc_verified: true,
                    enc_mode: "e2e".to_owned(),
                    ..Default::default()
                },
                1_700_000_000 + i,
                Instant::now(),
            );
        }
    });
    let s2 = store.clone();
    let d2 = Arc::clone(&dm_mu);
    let p2 = Arc::clone(&pending);
    let t2 = thread::spawn(move || {
        for i in 0..20 {
            let _ = dm_history_apply_change_with(
                &d2,
                &p2,
                &s2,
                "carol",
                DmChange {
                    action: DM_ACTION_EDIT.to_owned(),
                    reference: format!("c-{i}"),
                    from: "carol".to_owned(),
                    body: format!("edited-{i}"),
                    at: 1_700_000_100 + i,
                },
                Instant::now(),
            );
        }
    });
    t1.join().unwrap();
    t2.join().unwrap();

    // 4. DmHistoryContextGuard::capture checks id_gen2 == identity_gen.
    struct FlakyGenHost {
        dir: PathBuf,
        id: Identity,
        calls: AtomicUsize,
    }
    impl DmHistoryHost for FlakyGenHost {
        fn dm_history_dir(&self) -> Result<PathBuf, String> {
            Ok(self.dir.clone())
        }
        fn tab_snapshot(&self, tab_id: &str) -> (String, bool, bool, u64, u64) {
            let id_gen = self.calls.fetch_add(1, Ordering::SeqCst) as u64;
            (tab_id.to_owned(), true, true, 1, id_gen)
        }
        fn resolve_identity(&self, _tab_id: &str) -> Result<Identity, String> {
            Ok(self.id.clone())
        }
    }
    let guard = DmHistoryContextGuard::new(Arc::clone(&fence));
    let host = FlakyGenHost {
        dir: dir.clone(),
        id: me,
        calls: AtomicUsize::new(0),
    };
    assert_eq!(
        guard.context_for_tab(&host, "tab-1").unwrap_err(),
        ERR_DM_HISTORY_CONTEXT_CHANGED
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn regression_trust_on_confirmed_outside_lock_pin_target_fence_and_registry_cap() {
    let dir = temp_dir("reg-trust");
    let fence = Arc::new(DeletionFence::new());
    let store = DmTrustStore::new(&dir, Arc::clone(&fence));
    let me = gen_identity("me");
    let v1 = gen_identity("v1");
    let v2 = gen_identity("v2");
    let (pub_x, _) = generate_keypair().unwrap();
    let rec1 = signed_record_for("peer", pub_x, &v1);
    let rec2 = signed_record_for("peer", pub_x, &v2);
    let target = store
        .peer_pin_path(&me, "trust.invalid:9987", "peer")
        .unwrap();

    store
        .verify_peer_record_at("peer", &rec1, false, &target, None, || {})
        .unwrap();
    assert_eq!(
        store
            .verify_peer_record_at("peer", &rec2, false, &target, None, || {})
            .unwrap_err(),
        ERR_DM_IDENTITY_CHANGED
    );

    // on_confirmed must run ONCE and OUTSIDE trust_mu so calling back into
    // store (ratchet_reset_pending / clear_ratchet_reset) does not deadlock.
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);
    let confirmer = Arc::new(|_: &str, _: &str, _: &str, _: &str| true);
    store
        .verify_peer_record_at(
            "peer",
            &rec2,
            true,
            &target,
            Some(&(confirmer as _)),
            || {
                calls_c.fetch_add(1, Ordering::SeqCst);
                let token = store
                    .ratchet_reset_pending(&me, "trust.invalid:9987", "peer")
                    .unwrap()
                    .expect("ratchet reset token committed before on_confirmed");
                store
                    .clear_ratchet_reset(&me, "trust.invalid:9987", "peer", &token)
                    .unwrap();
            },
        )
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // PinTarget deletion fence cannot be defeated even if captured before deletion
    // (no evictable global owners map), and on_confirmed is NOT called on write_pin failure.
    let v3 = gen_identity("v3");
    let rec3 = signed_record_for("peer", pub_x, &v3);
    assert_eq!(
        store
            .verify_peer_record_at("peer", &rec3, false, &target, None, || {})
            .unwrap_err(),
        ERR_DM_IDENTITY_CHANGED
    );
    fence.mark_deleted(&me.public_key);
    let fail_calls = Arc::new(AtomicUsize::new(0));
    let fc = Arc::clone(&fail_calls);
    let confirmer2 = Arc::new(|_: &str, _: &str, _: &str, _: &str| true);
    let err = store
        .verify_peer_record_at(
            "peer",
            &rec3,
            true,
            &target,
            Some(&(confirmer2 as _)),
            || {
                fc.fetch_add(1, Ordering::SeqCst);
            },
        )
        .unwrap_err();
    assert_eq!(err, noxa_client::identity_local_data::ERR_IDENTITY_DELETED);
    assert_eq!(
        fail_calls.load(Ordering::SeqCst),
        0,
        "on_confirmed must never fire when write_pin fails"
    );

    // PeerConfirmationRegistry rejects at capacity instead of clearing existing prompts.
    let reg = PeerConfirmationRegistry::new();
    let mut ids = Vec::new();
    for i in 0..noxa_client::e2ee::MAX_PENDING_CONFIRMATIONS {
        let (ch, _rx) = reg
            .open(ContactIdentityChange {
                server: "s".to_owned(),
                contact: format!("u-{i}"),
                old_fingerprint: "a".repeat(64),
                new_fingerprint: "b".repeat(64),
                ..Default::default()
            })
            .expect("under cap");
        ids.push(ch.request_id);
    }
    assert!(
        reg.open(ContactIdentityChange {
            server: "s".to_owned(),
            contact: "overflow".to_owned(),
            old_fingerprint: "a".repeat(64),
            new_fingerprint: "b".repeat(64),
            ..Default::default()
        })
        .is_none(),
        "overflow must be rejected without clearing existing prompts"
    );
    assert!(
        reg.lookup(&ids[0]).is_some(),
        "existing legitimate prompt must survive capacity rejection"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn regression_scope_key_store_epoch_disconnect_and_dm_change_saturation() {
    // 1. ScopeKeyStore epoch prevents old leader from stealing a new session's pull.
    let store = ScopeKeyStore::new();
    let (leader1, q1, epoch1, _w1) = store.queue_pull(
        9,
        1,
        ScopeDecryptWork {
            resolve: Box::new(|| "old".to_owned()),
            emit: Box::new(|_| {}),
        },
    );
    assert!(leader1 && q1);
    store.clear();
    let (leader2, q2, epoch2, _w2) = store.queue_pull(
        9,
        1,
        ScopeDecryptWork {
            resolve: Box::new(|| "new".to_owned()),
            emit: Box::new(|_| {}),
        },
    );
    assert!(leader2 && q2 && epoch2 != epoch1);
    let (followers_old, still_current_old) = store.finish_queued_pull(9, 1, epoch1);
    assert!(!still_current_old && followers_old.is_empty());
    assert_eq!(
        store.stats().2,
        1,
        "new session's in_flight pull must remain intact"
    );
    let (_, still_current_new) = store.finish_queued_pull(9, 1, epoch2);
    assert!(still_current_new);
    assert_eq!(store.stats().2, 0);

    // 2. on_disconnect clears media_roster.
    let dir = temp_dir("reg-sat");
    let me = gen_identity("me");
    let (transport, ctrl) = make_controller(&dir, me.clone());
    ctrl.set_media_roster(HashMap::from([(
        "c1".to_owned(),
        MediaRosterEntry {
            channel: 1,
            unique_id: "alice".to_owned(),
            device: "d1".to_owned(),
            status: "online".to_owned(),
        },
    )]));
    assert!(!ctrl.media_roster().is_empty());
    ctrl.on_disconnect();
    assert!(ctrl.media_roster().is_empty());

    // 3. DM change under decrypt worker saturation is queued and drained (not dropped).
    let (transport2, ctrl2) = make_controller(&dir, me.clone());
    let me_uid = me.unique_id().unwrap();
    let (me_pub, me_priv) = me.x25519().unwrap();
    let peer = gen_identity("peer");
    let peer_uid = peer.unique_id().unwrap();
    let (peer_pub, peer_priv) = peer.x25519().unwrap();
    let peer_rec = signed_record_for(&peer_uid, peer_pub, &peer);
    let pin_target = ctrl2
        .trust
        .peer_pin_path(&me, "chat.example.test:9987", &peer_uid)
        .unwrap();
    ctrl2
        .trust
        .verify_peer_record_at(&peer_uid, &peer_rec, false, &pin_target, None, || {})
        .unwrap();
    ctrl2.dm_devices.put_pinned(
        &peer_uid,
        vec![DmTrustedDevice {
            device_id: "peer-dev".to_owned(),
            kind: "desktop".to_owned(),
            x25519: peer_pub,
            signing: load_public_key(&peer.public_key).unwrap(),
            first: true,
        }],
        ctrl2.dm_devices.epoch(),
        Instant::now(),
        &parse_key_record(&peer_rec, &peer_uid)
            .unwrap()
            .fingerprint(),
    );

    let recorded = Arc::new(Mutex::new(Vec::<String>::new()));
    let rec_c = Arc::clone(&recorded);
    ctrl2.set_dm_change_recorder(Some(Arc::new(move |p, c| {
        rec_c
            .lock()
            .unwrap()
            .push(format!("{p}:{}:{}", c.action, c.body));
        p.to_owned()
    })));

    // Saturate all MAX_ASYNC_DECRYPTS slots.
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    for _ in 0..MAX_ASYNC_DECRYPTS {
        let g = Arc::clone(&gate);
        assert!(ctrl2.start_decrypt("blocker", move |_| {
            let mut open = g.0.lock().unwrap();
            while !*open {
                open = g.1.wait(open).unwrap();
            }
        }));
    }
    let sealed_edit = seal_dm("saturated edit body", &me_pub, &peer_priv).unwrap();
    let _ = me_priv;
    let edit_chat = ChatBroadcast {
        from_unique_id: peer_uid.clone(),
        to_unique_id: me_uid,
        text: sealed_edit,
        enc: true,
        direct: true,
        recipient_device_id: "dev-desktop".to_owned(),
        sender_device_id: "peer-dev".to_owned(),
        sender_device_key: BASE64_STD.encode(peer_pub),
        dm_action: DM_ACTION_EDIT.to_owned(),
        ref_client_msg_id: "msg-42".to_owned(),
        ..Default::default()
    };
    let mut raw_chat = Vec::new();
    edit_chat.wire_encode(&mut raw_chat).unwrap();
    let payload = format!(
        r#"{{"type":"chat","data":{}}}"#,
        std::str::from_utf8(&raw_chat).unwrap()
    );
    assert!(ctrl2.maybe_decrypt_event(&payload).is_none());

    // Release blockers; finishing workers must drain the queued DM change!
    *gate.0.lock().unwrap() = true;
    gate.1.notify_all();
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        // The worker records the change before publishing its event.
        if transport2
            .events()
            .iter()
            .any(|(name, body)| name == "event" && body.contains("dm_changed"))
        {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *recorded.lock().unwrap(),
        vec![format!("{peer_uid}:edit:saturated edit body")],
        "DM change under worker saturation must be drained and never silently dropped"
    );
    let events = transport2.events();
    assert!(
        events
            .iter()
            .any(|(name, body)| name == "event" && body.contains("dm_changed")),
        "drained DM change must emit dm_changed event"
    );
    let _ = transport;
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn regression_revocations_deleted_fence_and_transitive_approver() {
    let dir = temp_dir("reg-rev");
    let fence = Arc::new(DeletionFence::new());
    let trust = Arc::new(DmTrustStore::new(&dir, Arc::clone(&fence)));
    let me = gen_identity("me");
    let own_store = OwnRevocationsStore::new();
    let signed_store = SignedRevocationsStore::new();

    // Empty addr still returns empty Ok, while deleted identity propagates ERR_IDENTITY_DELETED.
    assert!(
        own_store
            .load(&trust, &me, "", "me")
            .unwrap()
            .devices
            .is_empty()
    );
    assert!(
        signed_store
            .load_pins(&trust, &me, "", "peer")
            .unwrap()
            .is_empty()
    );
    fence.mark_deleted(&me.public_key);
    assert_eq!(
        own_store
            .load(&trust, &me, "srv.invalid:9987", "me")
            .unwrap_err(),
        noxa_client::identity_local_data::ERR_IDENTITY_DELETED
    );
    assert_eq!(
        signed_store
            .load_pins(&trust, &me, "srv.invalid:9987", "peer")
            .unwrap_err(),
        noxa_client::identity_local_data::ERR_IDENTITY_DELETED
    );
    assert_eq!(
        signed_store
            .pin(&trust, Some(&me), "srv.invalid:9987", "peer", &[])
            .unwrap_err(),
        noxa_client::identity_local_data::ERR_IDENTITY_DELETED
    );

    // Transitive revoked approver: root approves mid, mid approves leaf;
    // directory response includes root's signed revocation of mid in the same listing ->
    // dm_device_list MUST drop BOTH mid and leaf!
    let dir2 = temp_dir("reg-rev-trans");
    let me2 = gen_identity("me2");
    let peer_root = gen_identity("peer-root");
    let peer_mid = gen_identity("peer-mid");
    let peer_leaf = gen_identity("peer-leaf");
    let peer_uid = peer_root.unique_id().unwrap();
    let (root_x, _) = peer_root.x25519().unwrap();
    let (mid_x, _) = peer_mid.x25519().unwrap();
    let (leaf_x, _) = peer_leaf.x25519().unwrap();
    let root_x_b64 = BASE64_STD.encode(root_x);
    let mid_x_b64 = BASE64_STD.encode(mid_x);
    let leaf_x_b64 = BASE64_STD.encode(leaf_x);
    let peer_rec = signed_record_for(&peer_uid, root_x, &peer_root);

    let mid_approval = sign_challenge(
        &peer_root.private_key,
        &device_approval_transcript(&peer_uid, "root", &peer_mid.public_key, &mid_x_b64),
    )
    .unwrap()
    .to_vec();
    let leaf_approval = sign_challenge(
        &peer_mid.private_key,
        &device_approval_transcript(&peer_uid, "mid", &peer_leaf.public_key, &leaf_x_b64),
    )
    .unwrap()
    .to_vec();
    let rev_sig = sign_challenge(
        &peer_root.private_key,
        &device_revocation_transcript(
            &peer_uid,
            "root",
            "mid",
            &peer_mid.public_key,
            &mid_x_b64,
            1_800_000_000,
            DEVICE_REVOCATION_REASON_USER,
        ),
    )
    .unwrap()
    .to_vec();

    let (transport, ctrl) = make_controller(&dir2, me2.clone());
    let resp = KeyResponse {
        unique_id: peer_uid.clone(),
        public_key: peer_rec,
        devices: vec![
            DmDevice {
                device_id: "root".to_owned(),
                kind: "desktop".to_owned(),
                ed25519_public: peer_root.public_key.clone(),
                x25519_public: root_x_b64,
                first_device: true,
                ..Default::default()
            },
            DmDevice {
                device_id: "mid".to_owned(),
                kind: "desktop".to_owned(),
                ed25519_public: peer_mid.public_key.clone(),
                x25519_public: mid_x_b64.clone(),
                approved_by: "root".to_owned(),
                approval_signature: mid_approval,
                ..Default::default()
            },
            DmDevice {
                device_id: "leaf".to_owned(),
                kind: "mobile".to_owned(),
                ed25519_public: peer_leaf.public_key.clone(),
                x25519_public: leaf_x_b64,
                approved_by: "mid".to_owned(),
                approval_signature: leaf_approval,
                ..Default::default()
            },
        ],
        revocations: vec![DeviceRevocation {
            device_id: "mid".to_owned(),
            ed25519_public: peer_mid.public_key.clone(),
            x25519_public: mid_x_b64,
            revoked_at: 1_800_000_000,
            reason: DEVICE_REVOCATION_REASON_USER.to_owned(),
            signer_device_id: "root".to_owned(),
            signed_at: 1_800_000_000,
            signature: rev_sig,
        }],
    };
    transport.set_request_handler(move |_, _, _, _| Ok(wire_frame(MSG_KEY_RESPONSE, &resp)));

    let trusted = ctrl.dm_device_list(&peer_uid, true).unwrap();
    let ids: Vec<&str> = trusted.iter().map(|d| d.device_id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["root"],
        "both revoked approver `mid` and its descendant `leaf` must be excluded"
    );

    let _ = fs::remove_dir_all(&dir);
    let _ = fs::remove_dir_all(&dir2);
}

#[test]
fn an_own_message_takes_the_newest_timer_of_the_chat() {
    const NOW: f64 = 10_000.0;
    let record = |id: &str, own: bool, at: f64, ttl: i64, timer: Option<i64>| RatchetRecord {
        protocol: RATCHET_PROTOCOL.to_owned(),
        scope: "direct".to_owned(),
        purpose: "chat".to_owned(),
        peer: "ben".to_owned(),
        sender: if own { "ada" } else { "ben" }.to_owned(),
        logical_id: id.to_owned(),
        is_self: own,
        sent_at: at,
        body: ratchet_chat_body_with("text", at, ttl, timer),
        ..Default::default()
    };
    let ttl = |log: &DmLog, records: &[RatchetRecord]| {
        direct_message_ttl(log, "ben", "new", records, NOW)
    };
    let none = DmLog::default();
    let on = record("on", false, 100.0, 0, Some(300));
    let off = record("off", true, 200.0, 0, Some(0));
    assert_eq!(ttl(&none, &[]), 0);
    assert_eq!(ttl(&none, std::slice::from_ref(&on)), 300);
    assert_eq!(ttl(&none, &[on.clone(), off.clone()]), 0);

    // Another person, a group and a text that only has a time to live: no timer.
    let mut other = on.clone();
    other.peer = "eve".to_owned();
    let mut group = on.clone();
    group.scope = "group".to_owned();
    let normal = record("old", false, 100.0, 60, None);
    assert_eq!(ttl(&none, &[other, group, normal]), 0);

    // The log of the older app counts as well, whichever change is newer.
    let log = DmLog {
        disappearing: 3600,
        disappearing_at: 150.0,
        ..Default::default()
    };
    assert_eq!(ttl(&log, &[]), 3600);
    assert_eq!(ttl(&log, std::slice::from_ref(&on)), 3600);
    assert_eq!(ttl(&log, &[on.clone(), off.clone()]), 0);

    // A contact cannot switch the timer off with a date far ahead.
    let late_off = record("late", false, NOW + 90_000.0, 0, Some(0));
    assert_eq!(ttl(&none, &[on.clone(), late_off]), 300);
    let late_on = record("late", false, NOW + 90_000.0, 0, Some(30));
    assert_eq!(ttl(&none, &[off, late_on]), 30);

    // A message that waits for its answer is asked about as it was sent.
    assert_eq!(
        ttl(&none, &[on.clone(), record("new", true, 300.0, 0, None)]),
        0
    );
    assert_eq!(ttl(&none, &[on, record("new", true, 300.0, 60, None)]), 60);
}

#[test]
fn regression_disappearing_fail_closed_sweep_race_retry_and_stale_cache() {
    let dir = temp_dir("reg-disappear");
    let fence = Arc::new(DeletionFence::new());
    let me = gen_identity("me");
    let store = DmHistoryStore::for_identity(&dir, &me, Arc::clone(&fence)).unwrap();
    let dm_mu = Mutex::new(());

    // 1. disappearing_ttl: missing -> Ok(0), valid -> Ok(300), corrupt -> Err.
    assert_eq!(
        DmDisappearState::disappearing_ttl(&dm_mu, &store, "peer").unwrap(),
        0
    );
    store
        .save(DmLog {
            peer: "peer".to_owned(),
            disappearing: 300,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        DmDisappearState::disappearing_ttl(&dm_mu, &store, "peer").unwrap(),
        300
    );
    fs::write(store.path("peer"), b"corrupt-ciphertext").unwrap();
    assert!(
        DmDisappearState::disappearing_ttl(&dm_mu, &store, "peer").is_err(),
        "corrupt log must fail closed instead of returning 0"
    );
    let _ = fs::remove_file(store.path("peer"));

    // 2. Sweep retry on save failure: does NOT emit dm_expired when save fails,
    // and retries cleanly once fence/storage allows saving.
    store
        .save(DmLog {
            peer: "carol".to_owned(),
            messages: vec![DmEntry {
                from_unique_id: "carol".to_owned(),
                body: "secret plaintext".to_owned(),
                sent_at: 100,
                client_msg_id: "c1".to_owned(),
                ttl: 30,
                expires_at: 130,
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
    let disappear = DmDisappearState::new();
    let now_inst = Instant::now();
    // Simulate save failure via deletion fence:
    fence.mark_deleted(&me.public_key);
    let mut emitted = Vec::new();
    disappear.sweep(&dm_mu, &store, &[], false, 150, now_inst, |p, l| {
        emitted.push((p.to_owned(), l.len()));
    });
    assert!(
        emitted.is_empty(),
        "dm_expired must NOT be emitted when store.save fails"
    );
    // Still plaintext on disk, and next sweep must retry once storage recovers.
    assert_eq!(store.messages("carol").unwrap()[0].body, "secret plaintext");
    let fence2 = Arc::new(DeletionFence::new());
    let store_ok = DmHistoryStore::for_identity(&dir, &me, fence2).unwrap();
    disappear.sweep(&dm_mu, &store_ok, &[], false, 155, now_inst, |p, l| {
        emitted.push((p.to_owned(), l.len()));
    });
    assert_eq!(emitted, vec![("carol".to_owned(), 1)]);
    assert!(store_ok.messages("carol").unwrap()[0].body.is_empty());

    // 3. Sweep preserves note_disappearing(t > seen) arriving mid-sweep.
    let disappear2 = DmDisappearState::new();
    disappear2.note_disappearing(1000);
    // Store an entry due at 1000 and during on_expired note a new expiry at 1005.
    store_ok
        .save(DmLog {
            peer: "dave".to_owned(),
            messages: vec![DmEntry {
                from_unique_id: "dave".to_owned(),
                body: "first".to_owned(),
                sent_at: 970,
                client_msg_id: "d1".to_owned(),
                ttl: 30,
                expires_at: 1000,
                ..Default::default()
            }],
            ..Default::default()
        })
        .unwrap();
    disappear2.sweep(&dm_mu, &store_ok, &[], false, 1000, now_inst, |_, _| {
        // Simulates concurrent note_disappearing(1005) while sweep is running.
        store_ok
            .save(DmLog {
                peer: "eve".to_owned(),
                messages: vec![DmEntry {
                    from_unique_id: "eve".to_owned(),
                    body: "second".to_owned(),
                    sent_at: 975,
                    client_msg_id: "e1".to_owned(),
                    ttl: 30,
                    expires_at: 1005,
                    ..Default::default()
                }],
                ..Default::default()
            })
            .unwrap();
        disappear2.note_disappearing(1005);
    });
    let mut second_emitted = Vec::new();
    disappear2.sweep(&dm_mu, &store_ok, &[], false, 1005, now_inst, |p, l| {
        second_emitted.push((p.to_owned(), l.len()));
    });
    assert_eq!(
        second_emitted,
        vec![("eve".to_owned(), 1)],
        "expiry noted mid-sweep must not be dropped"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn regression_call_cache_epoch_media_debug_redaction_and_device_link_order() {
    // 1. CallMediaStateCache epoch rejects stale writeback after clear().
    let cache = CallMediaStateCache::new();
    let now = Instant::now();
    let calls = AtomicUsize::new(0);
    let _ = cache
        .fetch("call-1", false, now, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            cache.clear(); // disconnect during in-flight RPC
            Ok(CallResult {
                call: Some(CallSession {
                    id: "call-1".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        })
        .unwrap();
    let (_, from_cache) = cache
        .fetch("call-1", false, now, |_| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(CallResult {
                call: Some(CallSession {
                    id: "call-1".to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            })
        })
        .unwrap();
    assert!(!from_cache && calls.load(Ordering::SeqCst) == 2);

    // 2. MediaKeyEvent & MediaKeyRequest redact `data` in Debug output.
    let req = MediaKeyRequest {
        logical_id: "l1".to_owned(),
        principal: "alice".to_owned(),
        device: "d1".to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: MediaControlScope {
            scope_type: "channel-media".to_owned(),
            id: "1".to_owned(),
        },
        epoch: 1,
        expires_at: 100,
        data: br#"{"secret_key":"SUPER_SECRET_KEY_MATERIAL"}"#.to_vec(),
    };
    let dbg_req = format!("{req:?}");
    assert!(!dbg_req.contains("SUPER_SECRET_KEY_MATERIAL"));
    assert!(dbg_req.contains("[REDACTED]"));

    let ev = noxa_client::e2ee::MediaKeyEvent {
        sender: "alice".to_owned(),
        sender_device: "d1".to_owned(),
        kind: MEDIA_KEY_CONTROL_KIND.to_owned(),
        scope: req.scope.clone(),
        epoch: 1,
        expires_at: 100,
        data: Some(
            serde_json::value::RawValue::from_string(
                r#"{"secret_key":"ANOTHER_SECRET_KEY"}"#.to_owned(),
            )
            .unwrap(),
        ),
    };
    let dbg_ev = format!("{ev:?}");
    assert!(!dbg_ev.contains("ANOTHER_SECRET_KEY"));
    assert!(dbg_ev.contains("[REDACTED]"));

    // 3. build_device_link_view rejects control/whitespace URLs without mutating existing pending link.
    let me = gen_identity("me");
    let links = noxa_client::e2ee::DeviceLinkState::new();
    links.set_only_link(
        "existing".to_owned(),
        noxa_client::e2ee::DeviceLinkKeys {
            secret: vec![9u8; 32],
            code: "123456".to_owned(),
            claimed_ed25519: String::new(),
            claimed_x25519: String::new(),
        },
    );
    let bad_res = noxa_netproto::DeviceResult {
        link_id: "bad-link".to_owned(),
        secret: vec![1u8; 32],
        url: "https://chat.example.test/link\nmalicious".to_owned(),
        code: "654-321".to_owned(),
        ..Default::default()
    };
    assert!(
        noxa_client::e2ee::build_device_link_view(&bad_res, &me, "chat.example.test:9987", &links)
            .is_err()
    );
    assert!(
        links.get("existing").is_some(),
        "failed build_device_link_view must not overwrite existing pending link"
    );

    // 4. build_dm_copies rejects recipients with empty device IDs (deduplicated count check).
    let (pub_x, priv_x) = generate_keypair().unwrap();
    assert!(
        build_dm_copies(
            "hi",
            &priv_x,
            &[DmTrustedDevice {
                device_id: String::new(),
                kind: "desktop".to_owned(),
                x25519: pub_x,
                signing: [1u8; 32],
                first: true,
            }],
            &[],
            "self-dev",
        )
        .is_err()
    );
}

/// Only a server that shares no signing key at all is excused.
#[test]
fn a_missing_key_of_this_device_passes_only_when_every_key_is_missing() {
    let (own, _) = generate_identity_key_pair().unwrap();
    let (phone, _) = generate_identity_key_pair().unwrap();
    let list = |own_key: &str, phone_key: &str| {
        [("desktop", own_key), ("phone", phone_key)].map(|(id, key)| DeviceInfo {
            device_id: id.to_owned(),
            ed25519_public: key.to_owned(),
            current: id == "desktop",
            ..Default::default()
        })
    };
    let listed = |rows: &[DeviceInfo], id| own_device_listed(rows, id, &own, &[0; 32]);
    assert!(listed(&list(&own, &phone), "desktop"));
    assert!(listed(&list("", ""), "desktop"));
    assert!(!listed(&list("", &phone), "desktop"));
    assert!(!listed(&list(&phone, &phone), "desktop"));
    assert!(!listed(&list(&own, &phone), "phone"));
    assert!(!listed(&list(&own, &phone), ""));
}

#[test]
fn a_confirmed_device_never_vanishes_silently() {
    let device = |id: &str, key: u8| DmTrustedDevice {
        device_id: id.to_owned(),
        kind: "web".to_owned(),
        x25519: [key; 32],
        signing: noxa_auth::load_public_key(&gen_identity(id).public_key).unwrap(),
        first: false,
    };
    let info = |d: &DmTrustedDevice| {
        let view = DeviceView::hidden(d, DeviceWarning::Hidden);
        assert_eq!(listed_keys(&view.info), Some((d.signing, d.x25519)));
        view.info
    };
    let (tablet, other) = (device("tablet", 7), device("tablet", 9));
    let known = [tablet.clone()];
    let none = OwnDeviceRevocations::default();
    let warning = |listed: &[DeviceInfo], trusted: Option<&[DmTrustedDevice]>| {
        hidden_devices(&known, listed, trusted, &none, &[])
            .first()
            .map(|(_, warning)| *warning)
    };
    let reason =
        |listed: &[DeviceInfo], trusted: &[DmTrustedDevice]| warning(listed, Some(trusted));
    assert_eq!(reason(&[info(&tablet)], &known), None);
    // Left out of one list, of both, or listed as revoked, which proves nothing.
    assert_eq!(reason(&[], &known), Some(DeviceWarning::Hidden));
    assert_eq!(reason(&[], &[]), Some(DeviceWarning::HiddenGone));
    let mut revoked = info(&tablet);
    revoked.revoked_at = 5;
    assert_eq!(reason(&[revoked], &[]), Some(DeviceWarning::HiddenGone));
    // Back with another key; while the old one is still signed its row warns.
    let rekeyed = [info(&other)];
    assert_eq!(reason(&rekeyed, &[]), Some(DeviceWarning::HiddenRekeyed));
    assert_eq!(reason(&rekeyed, &known), None);
    // Without the directory nobody can say that it gets no messages any more.
    assert_eq!(warning(&[], None), Some(DeviceWarning::HiddenUnclear));
    assert_eq!(warning(&rekeyed, None), Some(DeviceWarning::HiddenRekeyed));
    // A server that shares no keys.
    let bare = DeviceInfo {
        device_id: "tablet".to_owned(),
        ..Default::default()
    };
    assert_eq!(reason(&[bare], &[]), None);
    // A revocation recorded here, or one signed on another device, ends it.
    let own = OwnDeviceRevocations {
        devices: vec!["tablet".to_owned()],
        ..Default::default()
    };
    assert!(hidden_devices(&known, &[], None, &own, &[]).is_empty());
    let pin = SignedRevocationPin {
        device_id: "tablet-2".to_owned(),
        ed25519_public: info(&tablet).ed25519_public,
        signer_id: "desktop".to_owned(),
        signed_at: 9,
    };
    assert!(hidden_devices(&known, &[], None, &none, &[pin]).is_empty());
}

#[test]
fn the_record_of_confirmed_devices_survives_failed_writes_and_is_never_replaced() {
    let dir = temp_dir("known-devices");
    let trust = DmTrustStore::new(&dir, Arc::new(DeletionFence::new()));
    let me = gen_identity("me");
    let addr = "known.invalid:9987";
    let device = |id: &str| DmTrustedDevice {
        device_id: id.to_owned(),
        kind: String::new(),
        x25519: [7; 32],
        signing: [8; 32],
        first: false,
    };
    let ids = |store: &KnownDevicesStore| {
        let known = store.load(&trust, &me, addr, "me").unwrap().unwrap();
        known.into_iter().map(|d| d.device_id).collect::<Vec<_>>()
    };
    let store = KnownDevicesStore::default();
    assert_eq!(store.load(&trust, &me, addr, "me").unwrap(), None);
    store
        .remember(&trust, &me, addr, "me", &[device("phone")])
        .unwrap();
    assert_eq!(ids(&KnownDevicesStore::default()), ["phone"]);

    // The file cannot be read or written: an error, and the file stays as it is.
    let records = dir.join("dm-identities");
    let file = std::fs::read_dir(&records)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|e| e == "json"))
        .unwrap();
    let good = std::fs::read(&file).unwrap();
    std::fs::write(&file, b"broken").unwrap();
    assert!(store.load(&trust, &me, addr, "me").is_err());
    let failed = store.remember(&trust, &me, addr, "me", &[device("tablet")]);
    assert!(failed.is_err());
    assert_eq!(std::fs::read(&file).unwrap(), b"broken");

    // What was not written is still known, and the next read retries it.
    std::fs::write(&file, good).unwrap();
    assert_eq!(ids(&store), ["phone", "tablet"]);
    assert_eq!(ids(&KnownDevicesStore::default()), ["phone", "tablet"]);
    let _ = std::fs::remove_dir_all(&dir);
}
