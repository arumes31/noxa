//! Unit, loopback TCP/TLS 1.3, loopback UDP, external stream, and live
//! PostgreSQL 17 integration tests for `noxa-server` (Phase 6 Wave 6A).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use noxa_auth::{
    ArgonParams, AuthService, Ban, LoginFailureLimiter, LoginFailureLimiterConfig, User,
    generate_identity_key_pair, hash_password_with_params, sign_login_challenge,
    unique_id_from_public_key,
};
use noxa_authorization::{
    Capability, ChannelPolicy, OverrideEffect, Role, RoleOverride, RolePolicy,
};
use noxa_broadcast::{Broadcaster, Observers, TreeSnapshot};
use noxa_channels::ChannelManager;
use noxa_config::{Config, GoDuration, INGRESS_SHIELD_AUTO};
use noxa_gocompat_time::Time;
use noxa_metrics::Metrics;
use noxa_netproto::{
    AUTHORIZATION_MODEL_ROLES_V1, AuthChallenge, AuthResponse, AuthSignature, Authenticate,
    BanList, BanListResponse, CLIENT_FEATURE_BOUND_LOGIN, CLIENT_FEATURE_GOODBYE,
    CLIENT_FEATURE_RESUME, CONTROL_CLOSE_EOF, CONTROL_CLOSE_KICKED, CONTROL_CLOSE_READ_ERROR,
    ChannelKey, ChannelSubscribe, DEPARTURE_CONNECTION_LOST, DEPARTURE_REPLACED,
    DEPARTURE_UPDATING, DisplayNameSaved, DisplayNameSet, Error as WireError, Frame, FrameError,
    GOODBYE_REASON_UPDATE, Goodbye, MSG_AUTH_CHALLENGE, MSG_AUTH_RESPONSE, MSG_AUTH_SIGNATURE,
    MSG_AUTHENTICATE, MSG_BAN_LIST, MSG_CHANNEL_KEY, MSG_CHANNEL_SUBSCRIBE, MSG_DISPLAY_NAME_SET,
    MSG_ERROR, MSG_EVENT, MSG_GOODBYE, MSG_HANDOVER_COMMIT, MSG_PING, MSG_POKE, MSG_PONG,
    MSG_SERVER_CONFIG_QUERY, MSG_SERVER_CONFIG_SET, MSG_SERVER_INFO_QUERY,
    MSG_SERVER_INFO_RESPONSE, MSG_SERVER_RULES, MSG_SERVER_RULES_ACCEPT, MSG_SET_STATUS,
    MSG_SNAPSHOT, MSG_SPOKEN_NAME_DATA, MSG_SPOKEN_NAME_GET, MSG_SUBSCRIPTION_STATE, MessageType,
    Ping, Poke, PokeAccepted, ServerConfig, ServerConfigQuery, ServerInfoQuery, ServerInfoResponse,
    ServerRules, ServerRulesAccept, SetStatus, SpokenNameData, SpokenNameGet, StatusSaved,
    SubscriptionState, UDP_MSG_PING, UDP_MSG_PONG, VoiceReceiverDiagnostics, VoiceTelemetry,
    WireEncode, decode, encode, solve_pow,
};
use noxa_olmdir::server_binding;
use noxa_rules::Pending as RulesPending;
use noxa_server::{
    AuthBackend, AuthServiceBackend, BackendError, BanAdminStore, ChannelManagerBackend,
    ChatKeySealer, Client, ContextMutex, Deps, ERR_CODE_PERMISSION_DENIED, EVENT_CHANNEL_CREATED,
    EVENT_USER_JOINED, ExternalConnInfo, HandoverStandby, IngressShield, IpRateLimiter,
    MAX_IP_RATE_BUCKETS, MAX_PREAUTH_PER_IP, PRESENCE_TRACKER_MAX, PgStoreBackend, PokeTracker,
    PowState, PreauthAdmission, PresenceTracker, ROLE_CHANNEL_DELIVERY, ResumeParked, ResumeStore,
    RulesBackend, ServerSettingsStore, SessionRequestBudget, SpeechNamesBackend,
    StaticRoleAuthority, TcpServer, UdpServer, UserEvent, VERIFIED_SECRETS_MAX, VerifiedSecrets,
    ban_value_for, classify_departure_reason, dedupe_nickname_against, event_envelope, ewma_rtt,
    goodbye_is_update, load_persisted_server_config, read_frame_limit_async, resume_binding,
    shutdown_seconds, write_frame_async,
};
use noxa_speechnames::Error as SpeechError;
use noxa_state::{Channel, Manager as StateManager};
use noxa_store::{BanRecord, Store};
use noxa_tlscert::{ensure as ensure_tls_cert, provider as tls_provider};
use noxa_traffic::Counter as TrafficCounter;
use tokio::io::{AsyncRead, AsyncWrite, duplex};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio_rustls::TlsConnector;

// --- Test Helpers & Fakes ---

struct InMemoryAuth {
    users: Mutex<HashMap<String, (User, String)>>, // unique_id -> (User, password)
    pubkeys: Mutex<HashMap<String, String>>,       // public_key -> unique_id
    bans: Mutex<Vec<Ban>>,
}

impl InMemoryAuth {
    fn new() -> Self {
        Self {
            users: Mutex::new(HashMap::new()),
            pubkeys: Mutex::new(HashMap::new()),
            bans: Mutex::new(Vec::new()),
        }
    }

    fn add_user(&self, user: User, password: &str, pubkey: Option<&str>) {
        if let Some(pk) = pubkey {
            self.pubkeys
                .lock()
                .unwrap()
                .insert(pk.to_string(), user.unique_id.clone());
        }
        self.users
            .lock()
            .unwrap()
            .insert(user.unique_id.clone(), (user, password.to_string()));
    }

    fn add_ban(&self, ban: Ban) {
        self.bans.lock().unwrap().push(ban);
    }
}

#[async_trait]
impl AuthBackend for InMemoryAuth {
    async fn authenticate_identifier(
        &self,
        identifier: &str,
        password: &str,
    ) -> Result<Option<User>, BackendError> {
        let users = self.users.lock().unwrap();
        for (u, pw) in users.values() {
            if u.nickname == identifier || u.unique_id == identifier {
                return if pw == password {
                    Ok(Some(u.clone()))
                } else {
                    Ok(None)
                };
            }
        }
        Err(BackendError::UserNotFound)
    }

    async fn authenticate_identity_challenge(
        &self,
        unique_id: &str,
        server_binding: &str,
        challenge: &[u8],
        signature: &[u8],
    ) -> Result<(String, bool), BackendError> {
        let pk_opt = {
            let pks = self.pubkeys.lock().unwrap();
            pks.iter()
                .find(|(_, uid)| uid.as_str() == unique_id)
                .map(|(pk, _)| pk.clone())
        };
        let Some(pk) = pk_opt else {
            return Err(BackendError::UserNotFound);
        };
        let ok =
            noxa_auth::verify_login_challenge(&pk, server_binding, challenge, signature).is_ok();
        Ok((pk, ok))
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
        unique_id: &str,
        ip: &str,
    ) -> Result<Option<Ban>, BackendError> {
        let bans = self.bans.lock().unwrap();
        for b in bans.iter() {
            if (b.ban_type == 0 && !ip.is_empty() && b.value == ip)
                || (b.ban_type == 1 && !unique_id.is_empty() && b.value == unique_id)
            {
                return Ok(Some(b.clone()));
            }
        }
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

struct InMemorySettings {
    values: Mutex<HashMap<String, (String, u32)>>,
}

impl InMemorySettings {
    fn new() -> Self {
        Self {
            values: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl ServerSettingsStore for InMemorySettings {
    async fn get_plain_server_settings(
        &self,
        keys: &[&str],
    ) -> Result<HashMap<String, String>, BackendError> {
        let map = self.values.lock().unwrap();
        let mut out = HashMap::new();
        for &k in keys {
            if let Some((val, key_id)) = map.get(k)
                && *key_id == 0
            {
                out.insert(k.to_string(), val.clone());
            }
        }
        Ok(out)
    }

    async fn set_server_settings(
        &self,
        values: &HashMap<String, String>,
        key_id: u32,
    ) -> Result<(), BackendError> {
        let mut map = self.values.lock().unwrap();
        for (k, v) in values {
            map.insert(k.clone(), (v.clone(), key_id));
        }
        Ok(())
    }

    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), BackendError> {
        Ok(self
            .values
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or_else(|| (String::new(), 0)))
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), BackendError> {
        self.values
            .lock()
            .unwrap()
            .insert(key.to_string(), (value.to_string(), key_id));
        Ok(())
    }
}

struct FakeChatKeySealer;

#[async_trait]
impl ChatKeySealer for FakeChatKeySealer {
    fn configured(&self) -> bool {
        true
    }

    async fn seal_current_for(
        &self,
        scope: i64,
        _x25519_public_key: &str,
    ) -> Result<Option<ChannelKey>, BackendError> {
        Ok(Some(ChannelKey {
            channel_id: scope,
            key_id: 1,
            sealed_key: "sealed-test-key".to_string(),
        }))
    }

    async fn rotate_scope_key(&self, _scope: i64) -> bool {
        true
    }
}

struct FakeBanAdmin(Vec<BanRecord>);

#[async_trait]
impl BanAdminStore for FakeBanAdmin {
    async fn ban_issuer(&self, _id: i64) -> Result<Option<i64>, BackendError> {
        Ok(None)
    }

    async fn list_bans(&self) -> Result<Vec<BanRecord>, BackendError> {
        Ok(self.0.clone())
    }

    async fn delete_ban(&self, _id: i64) -> Result<(), BackendError> {
        Ok(())
    }
}

async fn send_msg<W: AsyncWrite + Unpin, T: WireEncode>(w: &mut W, mt: MessageType, msg: &T) {
    let frame = encode(mt, msg).expect("encode");
    write_frame_async(w, &frame).await.expect("write");
}

async fn recv_frame<R: AsyncRead + Unpin>(r: &mut R) -> Frame {
    tokio::time::timeout(
        // Unoptimised password hashing takes seconds on a busy machine.
        Duration::from_secs(60),
        read_frame_limit_async(r, noxa_netproto::MAX_FRAME_SIZE),
    )
    .await
    .expect("read timeout")
    .expect("read frame")
}

async fn recv_reply<R: AsyncRead + Unpin>(r: &mut R) -> Frame {
    loop {
        let f = recv_frame(r).await;
        let mt = MessageType(f.msg_type);
        if mt != MSG_SNAPSHOT && mt != MSG_EVENT {
            return f;
        }
    }
}

// --- Unit Tests ---

#[tokio::test]
async fn context_mutex_timeout_and_raii_release() {
    let mu = Arc::new(ContextMutex::new());
    let g1 = mu.try_lock().expect("initial try_lock");
    assert!(mu.try_lock().is_none());
    assert!(mu.lock_timeout(Duration::from_millis(20)).await.is_none());
    drop(g1);
    let _g2 = mu
        .lock_timeout(Duration::from_millis(100))
        .await
        .expect("re-acquired after drop");
}

#[test]
fn verified_secrets_hmac_cache_and_rollover() {
    let cache = VerifiedSecrets::new();
    assert!(!cache.known("hash1", "secret1"));
    cache.remember("hash1", "secret1");
    assert!(cache.known("hash1", "secret1"));
    assert!(!cache.known("hash1", "wrong"));
    assert!(!cache.known("hash2", "secret1"));

    for i in 0..VERIFIED_SECRETS_MAX {
        cache.remember("h", &format!("s-{i}"));
    }
    assert!(cache.len() <= VERIFIED_SECRETS_MAX);
}

#[test]
fn preauth_admission_enforces_caps_and_raii_release() {
    let adm = Arc::new(PreauthAdmission::new(20, MAX_PREAUTH_PER_IP));
    let mut permits = Vec::new();
    for _ in 0..MAX_PREAUTH_PER_IP {
        permits.push(adm.try_acquire("192.0.2.1").expect("within per-ip cap"));
    }
    assert!(adm.try_acquire("192.0.2.1").is_none());
    assert_eq!(adm.count_for("192.0.2.1"), MAX_PREAUTH_PER_IP);
    assert_eq!(adm.total(), MAX_PREAUTH_PER_IP);

    // Other IP still allowed until global cap (20)
    let mut other = Vec::new();
    for _ in 0..4 {
        other.push(adm.try_acquire("192.0.2.2").expect("within global cap"));
    }
    assert!(adm.try_acquire("192.0.2.3").is_none());

    // Explicit release is idempotent and frees slot immediately
    permits[0].release();
    permits[0].release();
    assert_eq!(adm.count_for("192.0.2.1"), MAX_PREAUTH_PER_IP - 1);
    drop(permits);
    drop(other);
    assert_eq!(adm.total(), 0);
}

#[test]
fn session_request_budget_all_classes_and_refill() {
    let budget = SessionRequestBudget::new();
    let t0 = Time::from_unix(1_700_000_000, 0);
    // Class 5 (SetStatus): burst 5, rate 0.5/s
    for _ in 0..5 {
        assert!(budget.allow(MSG_SET_STATUS, t0));
    }
    assert!(!budget.allow(MSG_SET_STATUS, t0));
    // Ping is exempt
    for _ in 0..50 {
        assert!(budget.allow(MSG_PING, t0));
    }
    // After 2 seconds (+1.0 token at 0.5/s), one more SetStatus succeeds
    assert!(budget.allow(MSG_SET_STATUS, t0.add(2_000_000_000)));
    assert!(!budget.allow(MSG_SET_STATUS, t0.add(2_000_000_000)));
}

#[test]
fn ingress_shield_surge_detection_and_pow_single_use() {
    let shield = IngressShield::new();
    let mut cfg = Config::default();
    cfg.ingress_shield = INGRESS_SHIELD_AUTO.to_string();
    cfg.ingress_shield_arrivals = 4;
    cfg.ingress_shield_distinct_ips = 3;
    cfg.ingress_shield_hold = GoDuration::from_secs(30);
    cfg.ingress_shield_difficulty = 12;
    let settings = cfg.ingress_shield_settings();

    let t0 = Time::from_unix(1_700_000_000, 0);
    assert!(shield.note_arrival("10.0.0.1", t0, &settings).is_empty());
    assert!(
        shield
            .note_arrival("10.0.0.1", t0.add(100_000_000), &settings)
            .is_empty()
    );
    assert!(
        shield
            .note_arrival("10.0.0.2", t0.add(200_000_000), &settings)
            .is_empty()
    );
    let raised = shield.note_arrival("10.0.0.3", t0.add(300_000_000), &settings);
    assert_eq!(raised.len(), 1);
    assert!(raised[0].active);
    assert_eq!(raised[0].cause, "surge");

    // Still active during hold, lowers after 30s
    assert!(shield.active(t0.add(10_000_000_000), &settings).0);
    let (active_after, tr) = shield.active(t0.add(31_000_000_000), &settings);
    assert!(!active_after);
    assert_eq!(tr.unwrap().cause, "expired");

    // PoW challenge single-use & expiry
    let mut pow = PowState::default();
    let ch = pow.issue(12, t0).unwrap();
    let nonce = solve_pow(&ch, || false).unwrap();
    assert!(pow.consume(&ch.prefix, nonce, t0.add(1_000_000_000)));
    assert!(pow.passed);
    // Consuming a second time fails (prefix spent)
    assert!(!pow.consume(&ch.prefix, nonce, t0.add(2_000_000_000)));
}

#[test]
fn udp_rate_limiter_overflow_bucket_and_sweep() {
    let limiter = IpRateLimiter::new(10, 2).unwrap();
    let t0 = Time::from_unix(1_700_000_000, 0);
    assert!(limiter.allow("192.0.2.1", t0));
    assert!(limiter.allow("192.0.2.1", t0));
    assert!(!limiter.allow("192.0.2.1", t0));
    // After 100ms (+1 token at 10 pps)
    assert!(limiter.allow("192.0.2.1", t0.add(100_000_000)));

    // Sweep evicts buckets idle > 2 min
    limiter.sweep(t0.add(121_000_000_000));
    assert_eq!(limiter.bucket_count(), 0);

    // Fill to MAX_IP_RATE_BUCKETS -> extra IPs share overflow bucket instead of growing map
    for i in 0..MAX_IP_RATE_BUCKETS {
        let _ = limiter.allow(&format!("ip-{i}"), t0);
    }
    assert_eq!(limiter.bucket_count(), MAX_IP_RATE_BUCKETS);
    assert!(limiter.allow("overflow-1", t0));
    assert_eq!(limiter.bucket_count(), MAX_IP_RATE_BUCKETS);
}

#[test]
fn presence_poke_dedupe_rtt_and_departure_helpers() {
    let pokes = PokeTracker::new();
    let t0 = Time::from_unix(1_700_000_000, 0);
    assert!(pokes.allow("a->b", t0));
    assert!(!pokes.allow("a->b", t0.add(1_000_000_000)));
    assert!(pokes.allow("a->b", t0.add(3_000_000_000)));

    let taken: HashSet<String> = ["Alice".into(), "Alice#2".into(), "Alice#M1".into()]
        .into_iter()
        .collect();
    assert_eq!(dedupe_nickname_against("Alice", false, &taken), "Alice#3");
    assert_eq!(dedupe_nickname_against("Alice", true, &taken), "Alice#M2");
    assert_eq!(
        dedupe_nickname_against("Alice#M1", true, &taken),
        "Alice#M2"
    );

    assert_eq!(ewma_rtt(0, 80, false), 80);
    assert_eq!(ewma_rtt(80, 160, true), 90);
    assert_eq!(shutdown_seconds(Duration::from_millis(1)), 1);
    assert_eq!(shutdown_seconds(Duration::from_millis(1000)), 1);
    assert_eq!(shutdown_seconds(Duration::from_millis(1001)), 2);

    assert!(goodbye_is_update(
        format!(r#"{{"reason":"{GOODBYE_REASON_UPDATE}"}}"#).as_bytes()
    ));
    assert!(!goodbye_is_update(b"{}"));

    assert_eq!(
        classify_departure_reason(true, false, false, false, None, None),
        DEPARTURE_REPLACED
    );
    assert_eq!(
        classify_departure_reason(false, true, true, true, None, None),
        DEPARTURE_UPDATING
    );
    assert_eq!(
        classify_departure_reason(false, true, false, true, None, None),
        ""
    );
    assert_eq!(
        classify_departure_reason(false, false, false, true, Some(CONTROL_CLOSE_EOF), None),
        DEPARTURE_CONNECTION_LOST
    );
    assert_eq!(
        classify_departure_reason(false, false, false, false, Some(CONTROL_CLOSE_EOF), None),
        ""
    );
    assert_eq!(
        classify_departure_reason(
            false,
            false,
            false,
            false,
            Some(CONTROL_CLOSE_READ_ERROR),
            None
        ),
        DEPARTURE_CONNECTION_LOST
    );
    assert_eq!(
        classify_departure_reason(
            false,
            false,
            false,
            true,
            Some(CONTROL_CLOSE_EOF),
            Some(CONTROL_CLOSE_KICKED)
        ),
        ""
    );

    let ban_ip = BanRecord {
        id: 1,
        ban_type: 0,
        value: "203.0.113.5".into(),
        reason: "spam".into(),
        banned_by: "admin".into(),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        expires_at: None,
    };
    assert_eq!(ban_value_for(&ban_ip, false), "hidden");
    assert_eq!(ban_value_for(&ban_ip, true), "203.0.113.5");
}

#[test]
fn presence_tracker_reconnect_and_update_ghosts() {
    let pt = PresenceTracker::new();
    let t0 = Time::from_unix(1_700_000_000, 0);
    pt.note_departure("c1", "uid1|dev1", DEPARTURE_CONNECTION_LOST, 10, false, t0);
    assert!(pt.note_join("c2", "uid1|dev1", false, t0.add(5_000_000_000)));
    // Second join is not a reconnect (lost cue consumed)
    assert!(!pt.note_join("c3", "uid1|dev1", false, t0.add(6_000_000_000)));

    // Updating ghost + quiet return + connection-info masking for non-privileged viewers
    let ghost_connected_at = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let ghost = noxa_broadcast::ClientInfo {
        client_id: "c4".into(),
        unique_id: "uid2".into(),
        nickname: "Bob".into(),
        channel_id: 0,
        connected_at: Some(ghost_connected_at),
        ..Default::default()
    };
    pt.note_updating("uid2|dev2", ghost, DEPARTURE_UPDATING, false, t0);
    let mut snap_hidden = noxa_broadcast::TreeSnapshot::default();
    pt.decorate(
        &mut snap_hidden,
        |_| true,
        "other|dev",
        false,
        "uid-viewer",
        t0.add(1_000_000_000),
    );
    assert_eq!(snap_hidden.unassigned_clients.len(), 1);
    assert!(snap_hidden.unassigned_clients[0].updating);
    assert!(
        snap_hidden.unassigned_clients[0].connected_at.is_none(),
        "viewer without VIEW_CONNECTION_INFO must not see ghost connected_at"
    );
    let mut snap_priv = noxa_broadcast::TreeSnapshot::default();
    pt.decorate(
        &mut snap_priv,
        |_| true,
        "other|dev",
        true,
        "uid-admin",
        t0.add(1_000_000_000),
    );
    assert_eq!(
        snap_priv.unassigned_clients[0].connected_at,
        Some(ghost_connected_at)
    );
    assert!(pt.note_return("c5", "uid2|dev2", t0.add(2_000_000_000)));
}

#[test]
fn resume_store_lifecycle_and_binding() {
    assert_eq!(resume_binding("guest:abcd", ""), "guest:");
    assert_eq!(resume_binding("uid1", "pk1"), "uid1|pk1");

    let store = ResumeStore::new();
    let t0 = Time::from_unix(1_700_000_000, 0);
    let now = Arc::new(Mutex::new(t0));
    let now_clone = Arc::clone(&now);
    store.set_clock(Some(Arc::new(move || *now_clone.lock().unwrap())));

    let client = noxa_server::Client::new(
        "c-1".into(),
        "127.0.0.1:4000".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    let token = store.issue(&client, "uid1", "uid1|pk1");
    assert!(!token.is_empty());

    // Wrong binding leaves token untouched
    assert!(store.claim(&token, "uid1|wrong").is_none());
    assert_eq!(store.len(), 1);

    // Park and claim within grace window
    let parked = ResumeParked {
        client_id: "c-1".into(),
        unique_id: "uid1".into(),
        channel_id: 5,
        channel_password: String::new(),
        self_muted: true,
        self_deafened: false,
        server_muted: false,
        server_deafened: false,
        voice_revision: 0,
        status: "away".into(),
        status_message: "brb".into(),
        watching: Vec::new(),
        watchers: Vec::new(),
        silent: false,
    };
    assert!(store.park(&client, parked, t0));
    let (cid, owner) = store.claim(&token, "uid1|pk1").expect("claim");
    assert_eq!(cid, "c-1");
    assert!(Arc::ptr_eq(&owner, &client));
    let entry = store.take_parked(&cid).expect("take_parked");
    assert_eq!(entry.parked.as_ref().unwrap().channel_id, 5);
    assert_eq!(store.len(), 0);

    // Reinstate works while within grace window
    store.reinstate(entry);
    assert_eq!(store.len(), 1);
    // Past grace window -> claim fails and evicts
    *now.lock().unwrap() = t0.add(130_000_000_000);
    assert!(store.claim(&token, "uid1|pk1").is_none());
    assert_eq!(store.len(), 0);
}

// --- End-to-End Loopback Control Tests ---

#[tokio::test]
async fn live_tls13_loopback_ed25519_identity_auth_and_shutdown() {
    let tmp = std::env::temp_dir().join(format!("noxa-server-tls-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (cert, fingerprint) = ensure_tls_cert(&tmp, None, None, &["localhost"]).expect("tls cert");
    let cert_chain = cert.chain.clone();

    let (pub_pem, priv_pem) = generate_identity_key_pair().expect("ed25519 keypair");
    let uid = unique_id_from_public_key(&pub_pem).expect("uid");
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 42,
            unique_id: uid.clone(),
            nickname: "alice".into(),
            display_name: "Alice".into(),
            is_bot: true,
        },
        "secret-password",
        Some(&pub_pem),
    );

    let sm = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let traffic = Arc::new(TrafficCounter::new());
    let metrics = Arc::new(Metrics::new());

    let mut cfg = Config::default();
    cfg.tcp_addr = "127.0.0.1:0".to_string();
    cfg.tls_enabled = true;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            authority: Some(Arc::new(StaticRoleAuthority::with_everyone_caps(
                42,
                &[Capability::VIEW_CHANNEL, Capability::CONNECT],
            ))),
            traffic: Some(Arc::clone(&traffic)),
            metrics: Some(metrics),
            ..Deps::default()
        },
    );
    srv.use_tls_material(cert, fingerprint.clone());

    let srv_run = Arc::clone(&srv);
    let server_task = tokio::spawn(async move { srv_run.start().await });
    srv.wait_started().await;
    let addr = srv.local_addr().expect("bound addr");
    assert_eq!(srv.tls_fingerprint(), fingerprint);

    // Connect with TLS 1.3 using aws-lc-rs provider trusting the self-signed leaf
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_chain[0].clone()).expect("add root");
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(tls_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_cfg));
    let tcp = TcpStream::connect(addr).await.expect("tcp connect");
    let mut tls = connector
        .connect(
            rustls_pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .expect("tls 1.3 handshake");

    // Step 1: Request Ed25519 challenge with login-bound-v2
    send_msg(
        &mut tls,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".to_string(),
            client_features: vec![
                CLIENT_FEATURE_BOUND_LOGIN.to_string(),
                CLIENT_FEATURE_GOODBYE.to_string(),
                CLIENT_FEATURE_RESUME.to_string(),
            ],
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_string()],
            username: uid.clone(),
            ..Default::default()
        },
    )
    .await;
    let ch_frame = recv_frame(&mut tls).await;
    assert_eq!(MessageType(ch_frame.msg_type), MSG_AUTH_CHALLENGE);
    let ch = decode::<AuthChallenge>(Some(&ch_frame)).unwrap();

    // Step 2: Sign server-bound challenge and authenticate
    let binding = server_binding(&fingerprint).unwrap();
    let sig = sign_login_challenge(&priv_pem, &binding, &ch.challenge).expect("sign");
    send_msg(
        &mut tls,
        MSG_AUTH_SIGNATURE,
        &AuthSignature {
            unique_id: uid.clone(),
            signature: sig.to_vec(),
            ..Default::default()
        },
    )
    .await;
    let resp_frame = recv_frame(&mut tls).await;
    assert_eq!(MessageType(resp_frame.msg_type), MSG_AUTH_RESPONSE);
    let resp = decode::<AuthResponse>(Some(&resp_frame)).unwrap();
    assert!(resp.ok, "unexpected rejection: {}", resp.reason);
    assert_eq!(resp.unique_id, uid);
    assert_eq!(resp.nickname, "Alice");
    assert!(!resp.guest);
    assert!(!resp.resume_token.is_empty());
    assert_eq!(resp.tls_fingerprint, fingerprint);

    // Drain initial Snapshot + SubscriptionState
    let snap_frame = recv_frame(&mut tls).await;
    assert_eq!(MessageType(snap_frame.msg_type), MSG_SNAPSHOT);
    let sub_frame = recv_frame(&mut tls).await;
    assert_eq!(MessageType(sub_frame.msg_type), MSG_SUBSCRIPTION_STATE);

    // Bot flag propagated into state::Manager
    let state_client = sm.get_client(&resp.client_id).expect("in state");
    assert!(state_client.is_bot);

    // Ping/Pong & ServerInfoQuery
    send_msg(&mut tls, MSG_PING, &Ping).await;
    assert_eq!(MessageType(recv_reply(&mut tls).await.msg_type), MSG_PONG);

    send_msg(&mut tls, MSG_SERVER_INFO_QUERY, &ServerInfoQuery).await;
    let info_frame = recv_reply(&mut tls).await;
    assert_eq!(MessageType(info_frame.msg_type), MSG_SERVER_INFO_RESPONSE);
    let info = decode::<ServerInfoResponse>(Some(&info_frame)).unwrap();
    assert_eq!(info.clients_online, 1);
    assert!(info.overview.is_some());

    // Traffic counter recorded non-zero bytes
    let counts = traffic.snapshot();
    assert!(counts.in_bytes > 0 && counts.out_bytes > 0);

    // Graceful shutdown closes cleanly without hanging
    drop(tls);
    srv.shutdown(Duration::from_secs(5))
        .await
        .expect("shutdown");
    server_task.await.unwrap().expect("server exited cleanly");
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn password_auth_subscriptions_pokes_config_banlist_and_resume_handover() {
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 1,
            unique_id: "uid-admin".into(),
            nickname: "admin".into(),
            display_name: "Admin".into(),
            is_bot: false,
        },
        "admin-secret",
        None,
    );
    auth.add_user(
        User {
            id: 2,
            unique_id: "uid-bob".into(),
            nickname: "bob".into(),
            display_name: "Bob".into(),
            is_bot: false,
        },
        "bob-secret",
        None,
    );
    auth.add_ban(Ban {
        id: 99,
        ban_type: 0,
        value: "198.51.100.99".into(),
        reason: "abusive ip".into(),
        expires_at: None,
    });

    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 10,
        name: "General".into(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let settings = Arc::new(InMemorySettings::new());
    let ban_admin = Arc::new(FakeBanAdmin(vec![BanRecord {
        id: 7,
        ban_type: 0,
        value: "203.0.113.77".into(),
        reason: "flood".into(),
        banned_by: "admin".into(),
        created_at: time::OffsetDateTime::UNIX_EPOCH,
        expires_at: None,
    }]));

    let server_pw_hash = hash_password_with_params(
        "global-pass",
        ArgonParams {
            time: 1,
            memory: 64,
            threads: 1,
            key_len: 32,
            salt_len: 16,
        },
    )
    .unwrap();

    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    cfg.max_clients = 50;

    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            settings: Some(settings),
            ban_admin: Some(ban_admin),
            chat_key_sealer: Some(Arc::new(FakeChatKeySealer)),
            authority: Some(Arc::new(StaticRoleAuthority::new(RolePolicy {
                revision: 1,
                owner_id: 1,
                everyone_id: 1,
                roles: vec![noxa_authorization::Role {
                    id: 1,
                    name: "@everyone".into(),
                    permissions: vec![
                        Capability::VIEW_CHANNEL,
                        Capability::CONNECT,
                        Capability::POKE_MEMBERS,
                    ],
                    ..Default::default()
                }],
                channels: vec![noxa_authorization::ChannelPolicy {
                    channel_id: 10,
                    ..Default::default()
                }],
                ..Default::default()
            }))),
            server_password_hash: server_pw_hash,
            login_limiter: Some(LoginFailureLimiter::new(
                LoginFailureLimiterConfig::default(),
            )),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    // 1. IP-banned client rejected immediately before password check
    {
        let (mut cli, srv_conn) = duplex(16384);
        let s = Arc::clone(&srv);
        let h = tokio::spawn(async move {
            let _ = s
                .serve_external_conn(srv_conn, ExternalConnInfo::tcp("198.51.100.99:4000"))
                .await;
        });
        send_msg(
            &mut cli,
            MSG_AUTHENTICATE,
            &Authenticate {
                client_version: "0.7.1".into(),
                authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
                username: "admin".into(),
                password: "admin-secret".into(),
                server_password: "global-pass".into(),
                ..Default::default()
            },
        )
        .await;
        let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
        assert!(!resp.ok);
        assert_eq!(resp.reason, "banned: abusive ip");
        drop(cli);
        let _ = h.await;
    }

    // 2. Admin password login + X25519 key + resume feature
    let (mut admin_cli, admin_srv) = duplex(65536);
    let s1 = Arc::clone(&srv);
    let admin_task = tokio::spawn(async move {
        let _ = s1
            .serve_external_conn(admin_srv, ExternalConnInfo::tcp("192.0.2.1:5000"))
            .await;
    });
    send_msg(
        &mut admin_cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            client_features: vec![CLIENT_FEATURE_GOODBYE.into(), CLIENT_FEATURE_RESUME.into()],
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "admin".into(),
            password: "admin-secret".into(),
            server_password: "global-pass".into(),
            x25519_public_key: "x25519-admin-key".into(),
            ..Default::default()
        },
    )
    .await;
    let admin_auth = decode::<AuthResponse>(Some(&recv_frame(&mut admin_cli).await)).unwrap();
    assert!(admin_auth.ok, "admin auth failed: {}", admin_auth.reason);
    let _ = recv_frame(&mut admin_cli).await; // Snapshot
    let _ = recv_frame(&mut admin_cli).await; // SubscriptionState

    // 3. Subscribe to channel 10 -> receives ChannelKey + SubscriptionState([10])
    send_msg(
        &mut admin_cli,
        MSG_CHANNEL_SUBSCRIBE,
        &ChannelSubscribe {
            channel_ids: vec![10],
            subscribe: true,
        },
    )
    .await;
    let key_frame = recv_reply(&mut admin_cli).await;
    assert_eq!(MessageType(key_frame.msg_type), MSG_CHANNEL_KEY);
    let sub_frame = recv_reply(&mut admin_cli).await;
    assert_eq!(MessageType(sub_frame.msg_type), MSG_SUBSCRIPTION_STATE);
    let sub_state = decode::<SubscriptionState>(Some(&sub_frame)).unwrap();
    assert_eq!(sub_state.channel_ids, vec![10]);

    // Unsubscribe from channel 10 -> empty subscription state
    send_msg(
        &mut admin_cli,
        MSG_CHANNEL_SUBSCRIBE,
        &ChannelSubscribe {
            channel_ids: vec![10],
            subscribe: false,
        },
    )
    .await;
    let sub_after = decode::<SubscriptionState>(Some(&recv_reply(&mut admin_cli).await)).unwrap();
    assert!(sub_after.channel_ids.is_empty());

    // 4. ServerConfigQuery + ServerConfigSet + BanList (owner sees raw IP)
    send_msg(&mut admin_cli, MSG_SERVER_CONFIG_QUERY, &ServerConfigQuery).await;
    let cfg_resp = decode::<ServerConfig>(Some(&recv_reply(&mut admin_cli).await)).unwrap();
    assert_eq!(cfg_resp.max_clients, 50);

    send_msg(
        &mut admin_cli,
        MSG_SERVER_CONFIG_SET,
        &ServerConfig {
            max_clients: 200,
            client_timeout_seconds: 120,
            opus_bitrate: 48_000,
            opus_fec: true,
            opus_dtx: true,
            opus_stereo: true,
            media_limits_management: false,
        },
    )
    .await;
    let cfg_saved = decode::<ServerConfig>(Some(&recv_reply(&mut admin_cli).await)).unwrap();
    assert_eq!(cfg_saved.max_clients, 200);
    assert_eq!(srv.effective_max_clients().await, 200);

    send_msg(&mut admin_cli, MSG_BAN_LIST, &BanList).await;
    let bans = decode::<BanListResponse>(Some(&recv_reply(&mut admin_cli).await)).unwrap();
    assert_eq!(bans.bans.len(), 1);
    assert_eq!(bans.bans[0].value, "203.0.113.77");

    // 5. Bob logs in (reuses verifiedSecrets cache for "global-pass") & pokes Admin
    let (mut bob_cli, bob_srv) = duplex(65536);
    let s2 = Arc::clone(&srv);
    let bob_task = tokio::spawn(async move {
        let _ = s2
            .serve_external_conn(bob_srv, ExternalConnInfo::tcp("192.0.2.2:5001"))
            .await;
    });
    send_msg(
        &mut bob_cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "bob".into(),
            password: "bob-secret".into(),
            server_password: "global-pass".into(),
            ..Default::default()
        },
    )
    .await;
    let bob_auth = decode::<AuthResponse>(Some(&recv_frame(&mut bob_cli).await)).unwrap();
    assert!(bob_auth.ok);
    let _ = recv_frame(&mut bob_cli).await; // Snapshot
    let _ = recv_frame(&mut bob_cli).await; // SubscriptionState

    send_msg(
        &mut bob_cli,
        MSG_POKE,
        &Poke {
            ack_requested: true,
            client_id: admin_auth.client_id.clone(),
            message: "hey!".into(),
        },
    )
    .await;
    let poke_ack = decode::<PokeAccepted>(Some(&recv_reply(&mut bob_cli).await)).unwrap();
    assert_eq!(poke_ack.client_id, admin_auth.client_id);

    // 6. Update handover standby + commit transfers Admin's client_id seamlessly!
    let (mut standby_cli, standby_srv) = duplex(65536);
    let s3 = Arc::clone(&srv);
    let standby_task = tokio::spawn(async move {
        let _ = s3
            .serve_external_conn(standby_srv, ExternalConnInfo::tcp("192.0.2.1:5002"))
            .await;
    });
    send_msg(
        &mut standby_cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            client_features: vec![CLIENT_FEATURE_RESUME.into()],
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "admin".into(),
            password: "admin-secret".into(),
            server_password: "global-pass".into(),
            resume_token: admin_auth.resume_token.clone(),
            handover: true,
            ..Default::default()
        },
    )
    .await;
    let standby_resp = decode::<AuthResponse>(Some(&recv_frame(&mut standby_cli).await)).unwrap();
    assert!(standby_resp.ok && standby_resp.standby);
    assert_eq!(standby_resp.client_id, admin_auth.client_id);

    // Commit handover -> closes old admin_cli and continues under same client_id!
    send_msg(&mut standby_cli, MSG_HANDOVER_COMMIT, &Ping).await;
    let commit_resp = decode::<AuthResponse>(Some(&recv_frame(&mut standby_cli).await)).unwrap();
    assert!(commit_resp.ok && commit_resp.resumed && !commit_resp.standby);
    assert_eq!(commit_resp.client_id, admin_auth.client_id);
    assert_eq!(commit_resp.resume_token, admin_auth.resume_token);

    // 7. Server overview aggregates voice telemetry
    if let Some(c) = srv.client_by_id(&commit_resp.client_id) {
        let _ = sm.move_client(&commit_resp.client_id, 10);
        let epoch = sm.get_client(&commit_resp.client_id).unwrap().channel_epoch;
        c.set_voice_telemetry(
            VoiceTelemetry {
                channel_id: 10,
                tracks: vec![VoiceReceiverDiagnostics {
                    codec: "audio/opus".into(),
                    packets_received: Some(90.0),
                    packets_lost: Some(10.0),
                    jitter_ms: Some(4.5),
                    ..Default::default()
                }],
                ..Default::default()
            },
            epoch,
            SystemTime::now(),
        );
    }
    let overview = srv.server_overview(SystemTime::now()).unwrap();
    assert_eq!(overview.clients, 2);
    assert_eq!(overview.loss_samples, 1);
    assert_eq!(overview.jitter_samples, 1);
    assert!((overview.loss_percent.unwrap() - 10.0).abs() < 1e-6);
    assert!((overview.jitter_ms.unwrap() - 4.5).abs() < 1e-6);

    // Clean shutdown
    drop(admin_cli);
    drop(bob_cli);
    drop(standby_cli);
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    let _ = admin_task.await;
    let _ = bob_task.await;
    let _ = standby_task.await;
}

#[tokio::test]
async fn live_udp_ping_pong_rate_limit_and_traffic_metering() {
    let mut cfg = Config::default();
    cfg.udp_addr = "127.0.0.1:0".to_string();
    cfg.udp_rate_limit_pps = 1;
    cfg.udp_rate_burst = 3;
    let udp = UdpServer::new(cfg);
    let traffic = Arc::new(TrafficCounter::new());
    udp.set_traffic_counter(Some(Arc::clone(&traffic)));
    let metrics = Arc::new(Metrics::new());
    udp.set_metrics(Some(metrics));

    let udp_run = Arc::clone(&udp);
    let server_task = tokio::spawn(async move { udp_run.start().await });
    udp.wait_started().await;
    let addr = udp.local_addr().expect("udp bound");

    let client = UdpSocket::bind("127.0.0.1:0").await.expect("client bind");
    // 1. Valid ping -> pong
    client.send_to(&[UDP_MSG_PING], addr).await.unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buf))
        .await
        .expect("pong timeout")
        .expect("recv");
    assert_eq!(&buf[..n], &[UDP_MSG_PONG]);

    // 2. Unknown msg type & empty/extra bursts trigger dropped + rate-limited counters
    client.send_to(&[0xFF], addr).await.unwrap();
    client.send_to(&[UDP_MSG_PING], addr).await.unwrap();
    // 4th and 5th immediate packets exceed burst=3 -> rate limited
    client.send_to(&[UDP_MSG_PING], addr).await.unwrap();
    client.send_to(&[UDP_MSG_PING], addr).await.unwrap();

    // Wait boundedly for all 5 datagrams to be accounted for by the UDP workers.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        let st = udp.stats();
        if st.packets_received + st.packets_rate_limited >= 5
            && st.packets_processed >= st.packets_received
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for UDP packet processing: {st:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let st = udp.stats();
    assert_eq!(st.packets_received, 3);
    assert!(st.packets_rate_limited >= 2);
    assert!(st.packets_dropped >= 1);
    assert!(traffic.snapshot().in_bytes >= 5);
    assert!(traffic.snapshot().out_bytes >= 1);

    udp.shutdown();
    server_task.await.unwrap().expect("udp exited cleanly");
}

// --- Live PostgreSQL 17 Integration Test (skips cleanly when unset) ---

#[tokio::test]
async fn live_postgres_auth_channels_config_and_bans() {
    let Ok(dsn) = std::env::var("NOXA_TEST_DATABASE_URL") else {
        eprintln!(
            "skipping live_postgres_auth_channels_config_and_bans: NOXA_TEST_DATABASE_URL unset"
        );
        return;
    };

    let store = Arc::new(
        Store::new(&dsn, 8, 2, Duration::from_secs(60))
            .await
            .expect("connect postgres"),
    );
    store.migrate().await.expect("migrate");

    let auth_svc = Arc::new(AuthService::new(Arc::clone(&store)));
    let nick = format!("wave6a_{}", std::process::id());
    let pw = "Wave6aStrongPassword!123";
    let uid = auth_svc
        .register_user(&nick, pw)
        .await
        .expect("register user");
    let user = auth_svc.lookup_user(&uid).await.expect("lookup user");

    let sm = Arc::new(StateManager::new());
    let ch_mgr = ChannelManager::new(Some(Arc::clone(&store)), Arc::clone(&sm));
    let _ = ch_mgr.load_into_state().await;
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let pg_backend = Arc::new(PgStoreBackend::new(Arc::clone(&store)));

    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;

    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(Arc::new(AuthServiceBackend::new(Arc::clone(&auth_svc)))),
            state: Some(Arc::clone(&sm)),
            channels: Some(Arc::new(ChannelManagerBackend::new(Arc::clone(&ch_mgr)))),
            broadcast: Some(bc),
            audit: Some(pg_backend.clone()),
            ban_admin: Some(pg_backend.clone()),
            settings: Some(pg_backend.clone()),
            authority: Some(Arc::new(StaticRoleAuthority::new(RolePolicy {
                revision: 1,
                owner_id: user.id,
                everyone_id: 1,
                roles: vec![noxa_authorization::Role {
                    id: 1,
                    name: "@everyone".into(),
                    permissions: vec![Capability::VIEW_CHANNEL, Capability::CONNECT],
                    ..Default::default()
                }],
                ..Default::default()
            }))),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    let (mut cli, srv_conn) = duplex(65536);
    let srv_bg = Arc::clone(&srv);
    let conn_task = tokio::spawn(async move {
        let _ = srv_bg
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("127.0.0.1:41234"))
            .await;
    });

    // Authenticate with real Argon2id against PostgreSQL 17
    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: nick.clone(),
            password: pw.into(),
            ..Default::default()
        },
    )
    .await;
    let auth_resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(auth_resp.ok, "pg auth failed: {}", auth_resp.reason);
    assert_eq!(auth_resp.unique_id, uid);
    let _ = recv_frame(&mut cli).await; // Snapshot
    let _ = recv_frame(&mut cli).await; // SubscriptionState

    // Save runtime server config into PostgreSQL and reload with load_persisted_server_config
    send_msg(
        &mut cli,
        MSG_SERVER_CONFIG_SET,
        &ServerConfig {
            max_clients: 333,
            client_timeout_seconds: 150,
            opus_bitrate: 64_000,
            opus_fec: false,
            opus_dtx: true,
            opus_stereo: true,
            media_limits_management: false,
        },
    )
    .await;
    let saved = decode::<ServerConfig>(Some(&recv_reply(&mut cli).await)).unwrap();
    assert_eq!(saved.max_clients, 333);

    let mut reloaded = Config::default();
    load_persisted_server_config(&mut reloaded, pg_backend.as_ref())
        .await
        .expect("reload persisted config from pg");
    assert_eq!(reloaded.max_clients, 333);
    assert_eq!(reloaded.client_timeout_seconds, 150);
    assert_eq!(reloaded.default_opus_bitrate, 64_000);
    assert!(!reloaded.default_opus_fec);
    assert!(reloaded.default_opus_dtx);
    assert!(reloaded.default_opus_stereo);

    // Query BanList from PostgreSQL
    send_msg(&mut cli, MSG_BAN_LIST, &BanList).await;
    let ban_resp = decode::<BanListResponse>(Some(&recv_reply(&mut cli).await)).unwrap();
    assert!(ban_resp.bans.is_empty());

    // Update display name + clean Goodbye + shutdown
    send_msg(
        &mut cli,
        MSG_DISPLAY_NAME_SET,
        &DisplayNameSet {
            nickname: "PostgresUser".into(),
        },
    )
    .await;
    let dn = decode::<DisplayNameSaved>(Some(&recv_reply(&mut cli).await)).unwrap();
    assert_eq!(dn.nickname, "PostgresUser");

    send_msg(&mut cli, MSG_GOODBYE, &Goodbye::default()).await;
    drop(cli);
    let _ = conn_task.await;
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    ch_mgr.close();
    store.close();
}

// --- Regression Tests for Wave 6A Review Findings ---

struct FakeRules {
    text: String,
    hash: String,
    accepted: Mutex<HashMap<i64, String>>,
}

impl FakeRules {
    fn new(text: &str, hash: &str) -> Self {
        Self {
            text: text.to_string(),
            hash: hash.to_string(),
            accepted: Mutex::new(HashMap::new()),
        }
    }
}

#[async_trait]
impl RulesBackend for FakeRules {
    async fn pending(&self, user_id: i64) -> Result<RulesPending, BackendError> {
        let already = self
            .accepted
            .lock()
            .unwrap()
            .get(&user_id)
            .is_some_and(|h| h == &self.hash);
        Ok(RulesPending {
            text: self.text.clone(),
            hash: self.hash.clone(),
            pending: !self.hash.is_empty() && !already,
        })
    }

    async fn text(&self) -> Result<(String, String), BackendError> {
        Ok((self.text.clone(), self.hash.clone()))
    }

    async fn accept(&self, user_id: i64, hash: &str) -> Result<(), BackendError> {
        self.accepted
            .lock()
            .unwrap()
            .insert(user_id, hash.to_string());
        Ok(())
    }
}

struct PendingSpeechNames;

impl SpeechNamesBackend for PendingSpeechNames {
    fn enabled(&self) -> bool {
        true
    }

    fn touch(&self, _nickname: &str) {}

    fn clip(
        &self,
        _language: &str,
        _nickname: &str,
        _allow_synthesis: &dyn Fn() -> bool,
    ) -> (String, Result<Vec<u8>, SpeechError>) {
        ("en:speaker".to_string(), Err(SpeechError::Pending))
    }
}

#[tokio::test]
async fn role_broadcast_filters_restricted_channels_invisible_status_and_revoked_channel_delivery()
{
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 1,
            unique_id: "uid-admin".into(),
            nickname: "admin".into(),
            display_name: "Admin".into(),
            is_bot: false,
        },
        "admin-pw",
        None,
    );
    auth.add_user(
        User {
            id: 2,
            unique_id: "uid-member".into(),
            nickname: "member".into(),
            display_name: "Member".into(),
            is_bot: false,
        },
        "member-pw",
        None,
    );

    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 10,
        name: "Public".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 20,
        name: "Secret".into(),
        ..Default::default()
    });
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let policy_initial = RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".into(),
            permissions: vec![Capability::VIEW_CHANNEL, Capability::CONNECT],
            ..Default::default()
        }],
        channels: vec![
            ChannelPolicy {
                channel_id: 10,
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 20,
                overrides: vec![RoleOverride {
                    role_id: 1,
                    capability: Capability::VIEW_CHANNEL,
                    effect: OverrideEffect::DENY,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let authority = Arc::new(StaticRoleAuthority::new(policy_initial));

    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc.clone()),
            authority: Some(authority.clone()),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    let (mut admin_cli, admin_srv) = duplex(65536);
    let (mut member_cli, member_srv) = duplex(65536);
    let s1 = Arc::clone(&srv);
    let s2 = Arc::clone(&srv);
    let admin_task = tokio::spawn(async move {
        let _ = s1
            .serve_external_conn(admin_srv, ExternalConnInfo::tcp("192.0.2.10:5000"))
            .await;
    });
    let member_task = tokio::spawn(async move {
        let _ = s2
            .serve_external_conn(member_srv, ExternalConnInfo::tcp("192.0.2.11:5001"))
            .await;
    });

    // Authenticate admin (owner)
    send_msg(
        &mut admin_cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "admin".into(),
            password: "admin-pw".into(),
            ..Default::default()
        },
    )
    .await;
    let admin_auth = decode::<AuthResponse>(Some(&recv_frame(&mut admin_cli).await)).unwrap();
    assert!(admin_auth.ok);
    let _ = recv_frame(&mut admin_cli).await; // Snapshot
    let _ = recv_frame(&mut admin_cli).await; // SubscriptionState

    // Authenticate regular member
    send_msg(
        &mut member_cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "member".into(),
            password: "member-pw".into(),
            ..Default::default()
        },
    )
    .await;
    let member_auth = decode::<AuthResponse>(Some(&recv_frame(&mut member_cli).await)).unwrap();
    assert!(member_auth.ok);
    let _ = recv_frame(&mut member_cli).await; // Initial Snapshot
    let _ = recv_frame(&mut member_cli).await; // Initial SubscriptionState
    // Drain the structural snapshot triggered by member's own join broadcast.
    let join_snap_frame = recv_frame(&mut member_cli).await;
    assert_eq!(MessageType(join_snap_frame.msg_type), MSG_SNAPSHOT);

    // (a) Structural broadcast in role mode hides restricted channel 20 from member.
    srv.broadcast_event(
        EVENT_CHANNEL_CREATED,
        &serde_json::json!({ "channel_id": 20, "name": "Secret" }),
    );
    let struct_frame = recv_frame(&mut member_cli).await;
    assert_eq!(MessageType(struct_frame.msg_type), MSG_SNAPSHOT);
    let snap: TreeSnapshot = serde_json::from_slice(&struct_frame.payload).unwrap();
    let ch_ids: Vec<i64> = snap
        .root_channels
        .iter()
        .map(|c| c.channel.channel_id)
        .collect();
    assert_eq!(
        ch_ids,
        vec![10],
        "restricted channel 20 must be hidden from member"
    );

    // (b) Admin goes invisible -> member sees snapshot without admin, then subsequent
    // status_changed from invisible admin MUST NOT leak a frame to member!
    send_msg(
        &mut admin_cli,
        MSG_SET_STATUS,
        &SetStatus {
            status: "invisible".into(),
            message: "secret".into(),
            ack_requested: true,
            ..Default::default()
        },
    )
    .await;
    let ack = recv_reply(&mut admin_cli).await;
    let saved = decode::<StatusSaved>(Some(&ack)).unwrap();
    assert_eq!(saved.status, "invisible");
    // Member receives one snapshot removing admin from visible list.
    let gone_snap = recv_frame(&mut member_cli).await;
    assert_eq!(MessageType(gone_snap.msg_type), MSG_SNAPSHOT);
    let parsed_gone: TreeSnapshot = serde_json::from_slice(&gone_snap.payload).unwrap();
    assert!(
        parsed_gone
            .unassigned_clients
            .iter()
            .all(|c| c.client_id != admin_auth.client_id)
    );

    // Now invisible admin changes status_message while staying invisible:
    send_msg(
        &mut admin_cli,
        MSG_SET_STATUS,
        &SetStatus {
            status: "invisible".into(),
            message: "still hidden".into(),
            ack_requested: true,
            ..Default::default()
        },
    )
    .await;
    let _ = recv_reply(&mut admin_cli).await;
    // Member must NOT receive any snapshot or event for invisible admin's status update!
    let leaked = tokio::time::timeout(
        Duration::from_millis(150),
        read_frame_limit_async(&mut member_cli, noxa_netproto::MAX_FRAME_SIZE),
    )
    .await;
    assert!(
        leaked.is_err(),
        "invisible admin status_changed leaked to unprivileged member"
    );

    // (c) _role_channel_delivery: unwrapped when allowed, dropped when VIEW_CHANNEL revoked,
    // and unknown event types default-denied.
    let inner_chat = event_envelope(
        "chat",
        &serde_json::json!({
            "channel_id": "10",
            "from": "Admin",
            "text": "hello public",
            "mentions": ["uid-admin", "uid-member"],
        }),
    )
    .unwrap();
    let wrapped_ok = event_envelope(
        ROLE_CHANNEL_DELIVERY,
        &serde_json::json!({
            "channel_id": 10,
            "payload": serde_json::from_slice::<serde_json::Value>(&inner_chat).unwrap(),
        }),
    )
    .unwrap();
    bc.broadcast_to_client(&member_auth.client_id, &wrapped_ok)
        .unwrap();
    let chat_frame = recv_frame(&mut member_cli).await;
    assert_eq!(MessageType(chat_frame.msg_type), MSG_EVENT);
    let chat_json: serde_json::Value = serde_json::from_slice(&chat_frame.payload).unwrap();
    assert_eq!(chat_json["type"], "chat");
    assert_eq!(chat_json["data"]["text"], "hello public");
    assert_eq!(
        chat_json["data"]["mentions"],
        serde_json::json!(["uid-member"]),
        "mentions must be filtered to recipient only"
    );

    // Revoke VIEW_CHANNEL on channel 10 and queue another _role_channel_delivery + unknown event.
    authority.set_policy(RolePolicy {
        revision: 2,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".into(),
            permissions: vec![],
            ..Default::default()
        }],
        channels: vec![ChannelPolicy {
            channel_id: 10,
            ..Default::default()
        }],
        ..Default::default()
    });
    bc.broadcast_to_client(&member_auth.client_id, &wrapped_ok)
        .unwrap();
    let unknown_ev = event_envelope(
        "unknown_internal_secret_event",
        &serde_json::json!({"x": 1}),
    )
    .unwrap();
    bc.broadcast_to_client(&member_auth.client_id, &unknown_ev)
        .unwrap();
    let dropped = tokio::time::timeout(
        Duration::from_millis(150),
        read_frame_limit_async(&mut member_cli, noxa_netproto::MAX_FRAME_SIZE),
    )
    .await;
    assert!(
        dropped.is_err(),
        "revoked _role_channel_delivery and unknown events must be dropped"
    );

    drop(admin_cli);
    drop(member_cli);
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    let _ = admin_task.await;
    let _ = member_task.await;
}

#[tokio::test]
async fn legacy_mode_delivers_all_queued_structural_events_without_coalescing() {
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 1,
            unique_id: "uid-legacy".into(),
            nickname: "legacy".into(),
            display_name: "Legacy".into(),
            is_bot: false,
        },
        "pw",
        None,
    );
    let sm = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    // authority: None -> legacy mode!
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc.clone()),
            authority: None,
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    let (mut cli, srv_conn) = duplex(65536);
    let s = Arc::clone(&srv);
    let task = tokio::spawn(async move {
        let _ = s
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("192.0.2.20:5000"))
            .await;
    });

    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "legacy".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await;
    let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(resp.ok);
    let _ = recv_frame(&mut cli).await; // Snapshot
    let _ = recv_frame(&mut cli).await; // SubscriptionState
    let _ = recv_frame(&mut cli).await; // Own user_joined event

    // Queue 3 consecutive structural events back-to-back without yielding.
    for i in 1..=3 {
        let ev = event_envelope(
            EVENT_USER_JOINED,
            &UserEvent {
                client_id: format!("c-other-{i}"),
                nickname: format!("User{i}"),
                ..Default::default()
            },
        )
        .unwrap();
        bc.broadcast_to_client(&resp.client_id, &ev).unwrap();
    }

    let mut received_ids = Vec::new();
    for _ in 0..3 {
        let f = recv_frame(&mut cli).await;
        assert_eq!(MessageType(f.msg_type), MSG_EVENT);
        let v: serde_json::Value = serde_json::from_slice(&f.payload).unwrap();
        assert_eq!(v["type"], EVENT_USER_JOINED);
        received_ids.push(v["data"]["client_id"].as_str().unwrap().to_string());
    }
    assert_eq!(received_ids, vec!["c-other-1", "c-other-2", "c-other-3"]);

    drop(cli);
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn cancelled_handover_commit_and_claim_resume_do_not_leak() {
    let auth = Arc::new(InMemoryAuth::new());
    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::new(StateManager::new())),
            ..Deps::default()
        },
    );

    // 1. Cancelled claim_resume releases claim in ResumeStore via RAII Drop guard.
    let old_owner = Client::new(
        "c-old-live".into(),
        "127.0.0.1:4100".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    let new_client = Client::new(
        "c-new-claim".into(),
        "127.0.0.1:4101".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    let token =
        srv.resume_store()
            .issue(&old_owner, "uid-cancel", &resume_binding("uid-cancel", ""));
    assert_eq!(srv.resume_store().len(), 1);
    new_client.set_resume_offer(token, true);

    // Start claim_resume; old_owner never calls mark_gone(), so claim_resume suspends on wait_gone().
    // Cancelling the future must invoke abandon() via ResumeClaimGuard!
    let claim_fut = srv.claim_resume(&new_client, "uid-cancel");
    let timed_out = tokio::time::timeout(Duration::from_millis(40), claim_fut).await;
    assert!(timed_out.is_err());
    assert!(old_owner.is_closed());
    // Live entry was abandoned and deleted — zero leak!
    assert_eq!(srv.resume_store().len(), 0);

    // 2. Cancelled handle_handover_commit releases handover slot & standby state via RAII Drop guard.
    let live_owner = Client::new(
        "c-handover-owner".into(),
        "127.0.0.1:4200".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    let standby_client = Client::new(
        "c-handover-standby".into(),
        "127.0.0.1:4201".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    let h_token = srv
        .resume_store()
        .issue(&live_owner, "uid-h", &resume_binding("uid-h", ""));
    let target_cid = srv
        .resume_store()
        .begin_handover(&h_token, &resume_binding("uid-h", ""), &standby_client)
        .expect("begin_handover");
    assert_eq!(target_cid, "c-handover-owner");
    standby_client.set_handover_standby(HandoverStandby {
        token: h_token,
        client_id: target_cid,
        identity: noxa_server::AuthIdentity {
            unique_id: "uid-h".into(),
            nickname: "HandoverUser".into(),
            user_id: 7,
            bot: false,
            guest: false,
            custom_name: false,
        },
        deadline: Some(SystemTime::now() + Duration::from_secs(30)),
        committing: false,
        slot_held: false,
    });

    // handle_handover_commit reserves the handover slot then suspends inside claim_resume -> wait_gone().
    // Cancelling it must drop the reserved slot AND abandon the resume claim!
    let commit_fut = srv.handle_handover_commit(&standby_client);
    let commit_cancelled = tokio::time::timeout(Duration::from_millis(40), commit_fut).await;
    assert!(commit_cancelled.is_err());
    assert_eq!(
        srv.session_count(""),
        0,
        "handover slot reservation must not leak on cancellation"
    );
    assert!(!standby_client.handover_committing());
    assert_eq!(srv.resume_store().len(), 0);
}

#[tokio::test]
async fn server_disconnect_closes_socket_immediately_even_while_parked_for_resume() {
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 5,
            unique_id: "uid-park".into(),
            nickname: "parker".into(),
            display_name: "Parker".into(),
            is_bot: false,
        },
        "pw",
        None,
    );
    let sm = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            authority: Some(Arc::new(StaticRoleAuthority::with_everyone_caps(
                5,
                &[Capability::VIEW_CHANNEL, Capability::CONNECT],
            ))),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    let (mut cli, srv_conn) = duplex(65536);
    let s = Arc::clone(&srv);
    let task = tokio::spawn(async move {
        let _ = s
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("192.0.2.30:5000"))
            .await;
    });

    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            client_features: vec![CLIENT_FEATURE_GOODBYE.into(), CLIENT_FEATURE_RESUME.into()],
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "parker".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await;
    let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(resp.ok);
    let _ = recv_frame(&mut cli).await; // Snapshot
    let _ = recv_frame(&mut cli).await; // SubscriptionState

    // Trigger server-initiated disconnect while session is eligible to park for resume.
    let server_client = srv.client_by_id(&resp.client_id).expect("client present");
    server_client.mark_close_cause(CONTROL_CLOSE_READ_ERROR);
    server_client.close_connection();
    task.await.unwrap();

    // Session is still parked in ResumeStore holding Arc<Client>, yet peer MUST see EOF immediately!
    assert_eq!(srv.resume_store().len(), 1);
    let eof_res = tokio::time::timeout(Duration::from_millis(500), async {
        loop {
            match read_frame_limit_async(&mut cli, noxa_netproto::MAX_FRAME_SIZE).await {
                Ok(_) => continue, // drain any frame buffered before close (e.g. join snapshot)
                Err(err) => return err,
            }
        }
    })
    .await
    .expect("peer must observe EOF immediately rather than waiting 120s");
    assert!(
        matches!(eof_res, FrameError::Eof { .. }),
        "expected immediate EOF, got {eof_res:?}"
    );
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
}

#[tokio::test]
async fn deliver_scope_key_uses_fresh_state_e2e_key_and_enforces_view_channel() {
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 2,
            unique_id: "uid-e2e".into(),
            nickname: "e2e".into(),
            display_name: "E2E".into(),
            is_bot: false,
        },
        "pw",
        None,
    );
    let sm = Arc::new(StateManager::new());
    sm.add_channel(Channel {
        channel_id: 10,
        name: "Open".into(),
        ..Default::default()
    });
    sm.add_channel(Channel {
        channel_id: 20,
        name: "Restricted".into(),
        ..Default::default()
    });
    let authority = Arc::new(StaticRoleAuthority::new(RolePolicy {
        revision: 1,
        owner_id: 1,
        everyone_id: 1,
        roles: vec![Role {
            id: 1,
            name: "@everyone".into(),
            permissions: vec![Capability::VIEW_CHANNEL],
            ..Default::default()
        }],
        channels: vec![
            ChannelPolicy {
                channel_id: 10,
                ..Default::default()
            },
            ChannelPolicy {
                channel_id: 20,
                overrides: vec![RoleOverride {
                    role_id: 1,
                    capability: Capability::VIEW_CHANNEL,
                    effect: OverrideEffect::DENY,
                    ..Default::default()
                }],
                ..Default::default()
            },
        ],
        ..Default::default()
    }));
    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            authority: Some(authority),
            chat_key_sealer: Some(Arc::new(FakeChatKeySealer)),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    let (mut cli, srv_conn) = duplex(65536);
    let s = Arc::clone(&srv);
    let task = tokio::spawn(async move {
        let _ = s
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("192.0.2.40:5000"))
            .await;
    });

    // Authenticate WITHOUT an X25519 key initially.
    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "e2e".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await;
    let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(resp.ok);
    let _ = recv_frame(&mut cli).await; // Snapshot
    let _ = recv_frame(&mut cli).await; // SubscriptionState

    // Publish X25519 key post-auth into StateManager only (Client.x25519() remains empty!).
    sm.set_e2e_public_key(&resp.client_id, "post-auth-x25519-key");
    let client = srv.client_by_id(&resp.client_id).unwrap();
    assert!(client.x25519().is_empty());

    // Restricted channel 20 must be denied by VIEW_CHANNEL check.
    assert!(srv.deliver_scope_key(&client, 20).await.is_err());

    // Open channel 10 must read the fresh StateManager E2E key and send MSG_CHANNEL_KEY!
    srv.deliver_scope_key(&client, 10).await.unwrap();
    let key_frame = recv_frame(&mut cli).await;
    assert_eq!(MessageType(key_frame.msg_type), MSG_CHANNEL_KEY);
    let ck = decode::<ChannelKey>(Some(&key_frame)).unwrap();
    assert_eq!(ck.channel_id, 10);

    drop(cli);
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn failed_start_resets_lifecycle_state_allowing_retry() {
    let occupant = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = occupant.local_addr().unwrap();

    let mut cfg = Config::default();
    cfg.tcp_addr = addr.to_string();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(cfg, Deps::default());

    // First start fails because `occupant` already holds the port.
    let first = srv.start().await;
    assert!(first.is_err(), "expected bind failure while port occupied");
    assert!(srv.local_addr().is_none());

    // Release port and retry start() on the SAME TcpServer — must bind cleanly!
    drop(occupant);
    let srv_run = Arc::clone(&srv);
    let task = tokio::spawn(async move { srv_run.start().await });
    srv.wait_started().await;
    assert_eq!(srv.local_addr(), Some(addr));

    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    task.await.unwrap().expect("retry start exited cleanly");
}

#[tokio::test]
async fn pending_rules_gate_arms_on_login_and_unblocks_on_accept() {
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 10,
            unique_id: "uid-rules".into(),
            nickname: "ruleuser".into(),
            display_name: "RuleUser".into(),
            is_bot: false,
        },
        "pw",
        None,
    );
    let sm = Arc::new(StateManager::new());
    let rules = Arc::new(FakeRules::new("Be kind.", "hash-v1"));

    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            rules: Some(rules),
            authority: Some(Arc::new(StaticRoleAuthority::with_everyone_caps(
                10,
                &[Capability::VIEW_CHANNEL, Capability::CONNECT],
            ))),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();

    let (mut cli, srv_conn) = duplex(65536);
    let s = Arc::clone(&srv);
    let task = tokio::spawn(async move {
        let _ = s
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("192.0.2.50:5000"))
            .await;
    });

    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "ruleuser".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await;
    let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(resp.ok);
    let _ = recv_frame(&mut cli).await; // Snapshot
    let _ = recv_frame(&mut cli).await; // SubscriptionState
    let rules_frame = recv_frame(&mut cli).await;
    assert_eq!(MessageType(rules_frame.msg_type), MSG_SERVER_RULES);
    let sr = decode::<ServerRules>(Some(&rules_frame)).unwrap();
    assert_eq!(sr.text, "Be kind.");
    assert_eq!(sr.hash, "hash-v1");

    // Client must have rules_blocked() armed and non-exempt command rejected!
    let client = srv.client_by_id(&resp.client_id).unwrap();
    assert!(client.rules_blocked());

    send_msg(
        &mut cli,
        MSG_SET_STATUS,
        &SetStatus {
            status: "away".into(),
            ack_requested: true,
            ..Default::default()
        },
    )
    .await;
    let err_frame = recv_reply(&mut cli).await;
    assert_eq!(MessageType(err_frame.msg_type), MSG_ERROR);
    let wire_err = decode::<WireError>(Some(&err_frame)).unwrap();
    assert_eq!(wire_err.code, ERR_CODE_PERMISSION_DENIED);

    // Accept the rules -> empty ServerRules ack, gate cleared, SetStatus succeeds!
    send_msg(
        &mut cli,
        MSG_SERVER_RULES_ACCEPT,
        &ServerRulesAccept {
            hash: "hash-v1".into(),
        },
    )
    .await;
    let accept_ack = recv_reply(&mut cli).await;
    assert_eq!(MessageType(accept_ack.msg_type), MSG_SERVER_RULES);
    let cleared = decode::<ServerRules>(Some(&accept_ack)).unwrap();
    assert!(cleared.hash.is_empty());
    assert!(!client.rules_blocked());

    send_msg(
        &mut cli,
        MSG_SET_STATUS,
        &SetStatus {
            status: "away".into(),
            ack_requested: true,
            ..Default::default()
        },
    )
    .await;
    let status_ack = recv_reply(&mut cli).await;
    let saved = decode::<StatusSaved>(Some(&status_ack)).unwrap();
    assert_eq!(saved.status, "away");

    drop(cli);
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn udp_backward_clock_presence_cap_and_spoken_name_pending_key() {
    // 1. Backward NTP clock jump does not drive IpRateLimiter tokens negative.
    let limiter = IpRateLimiter::new(10, 2).unwrap();
    let t1 = Time::from_unix(1_700_000_100, 0);
    assert!(limiter.allow("192.0.2.9", t1));
    // Clock jumps backwards by 60 seconds -> second burst token must still be available!
    let t_back = Time::from_unix(1_700_000_040, 0);
    assert!(limiter.allow("192.0.2.9", t_back));

    // 2. PresenceTracker::note_return respects PRESENCE_TRACKER_MAX.
    let pt = PresenceTracker::new();
    let t0 = Time::from_unix(1_700_000_000, 0);
    for i in 0..(PRESENCE_TRACKER_MAX + 50) {
        pt.note_departure(&format!("d-{i}"), "", "disconnected", 0, false, t0);
    }
    let ghost = noxa_broadcast::ClientInfo {
        client_id: "g-return".into(),
        unique_id: "uid-ret".into(),
        nickname: "Ret".into(),
        channel_id: 0,
        ..Default::default()
    };
    pt.note_updating("uid-ret|dev", ghost, DEPARTURE_UPDATING, false, t0);
    assert!(pt.note_return("c-new", "uid-ret|dev", t0.add(1_000_000_000)));
    let mut snap = TreeSnapshot::default();
    pt.decorate(
        &mut snap,
        |_| true,
        "viewer|dev",
        true,
        "uid-viewer",
        t0.add(2_000_000_000),
    );
    assert!(snap.departures.len() <= PRESENCE_TRACKER_MAX);
    assert_eq!(
        snap.departures.get("g-return").map(String::as_str),
        Some(DEPARTURE_REPLACED)
    );

    // 3. handle_spoken_name_get preserves reply.key on SpeechError::Pending.
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 1,
            unique_id: "uid-sp".into(),
            nickname: "speaker".into(),
            display_name: "Speaker".into(),
            is_bot: false,
        },
        "pw",
        None,
    );
    let sm = Arc::new(StateManager::new());
    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            speech_names: Some(Arc::new(PendingSpeechNames)),
            authority: Some(Arc::new(StaticRoleAuthority::with_everyone_caps(
                1,
                &[Capability::VIEW_CHANNEL],
            ))),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();
    let (mut cli, srv_conn) = duplex(65536);
    let s = Arc::clone(&srv);
    let task = tokio::spawn(async move {
        let _ = s
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("192.0.2.60:5000"))
            .await;
    });
    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "speaker".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await;
    let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(resp.ok);
    let _ = recv_frame(&mut cli).await; // Snapshot
    let _ = recv_frame(&mut cli).await; // SubscriptionState

    send_msg(
        &mut cli,
        MSG_SPOKEN_NAME_GET,
        &SpokenNameGet {
            client_id: resp.client_id.clone(),
            language: "en".into(),
        },
    )
    .await;
    let sp_frame = recv_reply(&mut cli).await;
    assert_eq!(MessageType(sp_frame.msg_type), MSG_SPOKEN_NAME_DATA);
    let sp = decode::<SpokenNameData>(Some(&sp_frame)).unwrap();
    assert!(sp.pending);
    assert_eq!(sp.key, "en:speaker");

    drop(cli);
    srv.shutdown(Duration::from_secs(5)).await.unwrap();
    let _ = task.await;
}

#[tokio::test]
async fn coderabbit_wave6a_regressions_udp_resume_disconnect_cancel_and_authz() {
    // 1. UDP bind failure wakes wait_started() immediately instead of hanging.
    let occupier = UdpSocket::bind("127.0.0.1:0").await.expect("occupy port");
    let occupied_addr = occupier.local_addr().unwrap();
    let mut ucfg = Config::default();
    ucfg.udp_addr = occupied_addr.to_string();
    let bad_udp = UdpServer::new(ucfg);
    let bad_udp_run = Arc::clone(&bad_udp);
    let start_task = tokio::spawn(async move { bad_udp_run.start().await });
    tokio::time::timeout(Duration::from_secs(2), bad_udp.wait_started())
        .await
        .expect("wait_started must wake on bind failure");
    assert!(start_task.await.unwrap().is_err());
    drop(occupier);

    // 2. ResumeStore::abandon on a parked claim restores by_hash so retries succeed.
    let store = ResumeStore::new();
    let t0 = Time::from_unix(1_700_000_000, 0);
    store.set_clock(Some(Arc::new(move || t0)));
    let owner = noxa_server::Client::new(
        "c-park".into(),
        "127.0.0.1:4100".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    let token = store.issue(&owner, "uid-p", "uid-p|key");
    assert!(store.park(
        &owner,
        noxa_server::ResumeParked {
            client_id: "c-park".into(),
            unique_id: "uid-p".into(),
            channel_id: 0,
            channel_password: String::new(),
            self_muted: false,
            self_deafened: false,
            server_muted: false,
            server_deafened: false,
            voice_revision: 0,
            status: String::new(),
            status_message: String::new(),
            watching: Vec::new(),
            watchers: Vec::new(),
            silent: false,
        },
        t0,
    ));
    let (claimed_cid, _) = store.claim(&token, "uid-p|key").expect("first claim");
    assert_eq!(claimed_cid, "c-park");
    store.abandon(&claimed_cid);
    let (reclaimed_cid, _) = store
        .claim(&token, "uid-p|key")
        .expect("parked entry must remain claimable after abandon");
    assert_eq!(reclaimed_cid, "c-park");

    // 3. Cancelled serve_external_conn runs full teardown and drops active_conns to 0.
    let auth = Arc::new(InMemoryAuth::new());
    auth.add_user(
        User {
            id: 1,
            unique_id: "uid-cancel".into(),
            nickname: "canceluser".into(),
            display_name: "CancelUser".into(),
            is_bot: false,
        },
        "pw",
        None,
    );
    let sm = Arc::new(StateManager::new());
    let mut cfg = Config::default();
    cfg.tls_enabled = false;
    cfg.quic_enabled = false;
    let srv = TcpServer::new(
        cfg,
        Deps {
            auth: Some(auth),
            state: Some(Arc::clone(&sm)),
            authority: Some(Arc::new(StaticRoleAuthority::with_everyone_caps(
                1,
                &[Capability::VIEW_CHANNEL],
            ))),
            ..Deps::default()
        },
    );
    srv.mark_running_for_external();
    let (mut cli, srv_conn) = duplex(65536);
    let s = Arc::clone(&srv);
    let conn_task = tokio::spawn(async move {
        let _ = s
            .serve_external_conn(srv_conn, ExternalConnInfo::tcp("192.0.2.88:5000"))
            .await;
    });
    send_msg(
        &mut cli,
        MSG_AUTHENTICATE,
        &Authenticate {
            client_version: "0.7.1".into(),
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.into()],
            username: "canceluser".into(),
            password: "pw".into(),
            ..Default::default()
        },
    )
    .await;
    let resp = decode::<AuthResponse>(Some(&recv_frame(&mut cli).await)).unwrap();
    assert!(resp.ok);
    assert!(sm.get_client(&resp.client_id).is_some());

    // Cancel the external connection task externally while still connected.
    conn_task.abort();
    let _ = conn_task.await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while sm.get_client(&resp.client_id).is_some() || srv.client_by_id(&resp.client_id).is_some() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "cancelled serve_external_conn leaked client state"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // shutdown() drains active_conns to 0 immediately because teardown completed.
    srv.shutdown(Duration::from_secs(2))
        .await
        .expect("shutdown drains cleanly after cancelled external conn");

    // 4. Repeat on_disconnect preserves a parked resume token instead of revoking it.
    let sm2 = Arc::new(StateManager::new());
    let mut cfg2 = Config::default();
    cfg2.tls_enabled = false;
    cfg2.quic_enabled = false;
    let srv2 = TcpServer::new(
        cfg2,
        Deps {
            state: Some(Arc::clone(&sm2)),
            ..Deps::default()
        },
    );
    let c = noxa_server::Client::new(
        "c-rep".into(),
        "127.0.0.1:4200".into(),
        false,
        String::new(),
        "tcp",
        None,
    );
    c.set_identity("uid-rep", "Rep", 7, false);
    c.mark_goodbye(true); // updating departure -> eligible for parking
    sm2.add_client(noxa_state::Client {
        client_id: "c-rep".into(),
        user_id: 7,
        unique_id: "uid-rep".into(),
        nickname: "Rep".into(),
        ..Default::default()
    });
    let tok = srv2.resume_store().issue(&c, "uid-rep", "uid-rep|");
    srv2.on_disconnect(&c).await;
    // Second call must be a no-op and preserve the parked token.
    srv2.on_disconnect(&c).await;
    assert!(
        srv2.resume_store().claim(&tok, "uid-rep|").is_some(),
        "repeat on_disconnect must not revoke a parked resume token"
    );
}

#[tokio::test]
async fn tls13_cipher_suite_curve_and_alpn_parity() {
    use rustls::{CipherSuite, NamedGroup, ProtocolVersion};
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_rustls::TlsAcceptor;

    // 1. Verify noxa_tlscert::provider() exposes Go's exact KX groups in order
    //    and the 3 standard RFC 8446 TLS 1.3 cipher suites.
    let provider = tls_provider();
    let kx_names: Vec<NamedGroup> = provider.kx_groups.iter().map(|g| g.name()).collect();
    assert_eq!(
        kx_names,
        vec![
            NamedGroup::X25519MLKEM768,
            NamedGroup::X25519,
            NamedGroup::secp256r1,
        ],
        "KX groups must match Go tlscert.CurvePreferences() order"
    );
    let tls13_suites: Vec<CipherSuite> = provider
        .cipher_suites
        .iter()
        .filter(|s| s.version() == &rustls::version::TLS13)
        .map(|s| s.suite())
        .collect();
    assert_eq!(
        tls13_suites,
        vec![
            CipherSuite::TLS13_AES_256_GCM_SHA384,
            CipherSuite::TLS13_AES_128_GCM_SHA256,
            CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
        ],
        "TLS 1.3 cipher suites must match RFC 8446 standard suites"
    );

    // 2. Verify build_tls13_server_config has empty ALPN on TCP (QUIC-only ALPN).
    let tmp = std::env::temp_dir().join(format!("noxa-server-tls13-parity-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    let (cert, _fp) = ensure_tls_cert(&tmp, None, None, &["localhost"]).expect("tls cert");
    let cert_chain = cert.chain.clone();
    let server_cfg =
        noxa_server::build_tls13_server_config(&cert).expect("build_tls13_server_config");
    assert!(
        server_cfg.alpn_protocols.is_empty(),
        "TCP TLS config must advertise empty ALPN (noxa-control-v1 is QUIC-only)"
    );

    let acceptor = TlsAcceptor::from(Arc::clone(&server_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");

    // 3. Verify TLS 1.2-only ClientHello (no supported_versions extension) is refused.
    let accept_tls12 = {
        let acceptor = acceptor.clone();
        tokio::spawn(async move {
            let (sock, _) = listener.accept().await.expect("accept tls12");
            let res = acceptor.accept(sock).await;
            (listener, res)
        })
    };
    let mut raw_cli = TcpStream::connect(addr).await.expect("connect tls12");
    let mut client_hello = Vec::with_capacity(54);
    // TLS record header: Handshake (0x16), record version TLS 1.0 (0x03, 0x01), length 49 (0x0031)
    client_hello.extend_from_slice(&[0x16, 0x03, 0x01, 0x00, 0x31]);
    // Handshake header: ClientHello (0x01), length 45 (0x00002d)
    client_hello.extend_from_slice(&[0x01, 0x00, 0x00, 0x2d]);
    // ClientHello body: legacy_version TLS 1.2 (0x03, 0x03), 32-byte random, empty session_id,
    // 2 TLS 1.2 ECDHE suites, null compression, empty extensions (no supported_versions).
    client_hello.extend_from_slice(&[0x03, 0x03]);
    client_hello.extend_from_slice(&[0x42; 32]);
    client_hello.push(0x00);
    client_hello.extend_from_slice(&[0x00, 0x04, 0xc0, 0x2b, 0xc0, 0x2f]);
    client_hello.extend_from_slice(&[0x01, 0x00]);
    client_hello.extend_from_slice(&[0x00, 0x00]);
    raw_cli
        .write_all(&client_hello)
        .await
        .expect("write tls12 ClientHello");
    let mut alert = [0u8; 7];
    tokio::time::timeout(Duration::from_secs(5), raw_cli.read_exact(&mut alert))
        .await
        .expect("timed out reading TLS alert")
        .expect("read TLS alert record");
    assert_eq!(
        alert[0], 0x15,
        "server must reply with TLS Alert record, not ServerHello"
    );
    assert_eq!(alert[5], 0x02, "TLS alert level must be fatal (0x02)");
    assert!(
        matches!(alert[6], 0x46 | 0x28),
        "TLS alert description must be protocol_version (0x46) or handshake_failure (0x28), got 0x{:02x}",
        alert[6]
    );
    drop(raw_cli);
    let (listener, tls12_res) = accept_tls12.await.expect("join tls12 accept");
    let tls12_err = tls12_res.expect_err("TLS 1.3-only server must refuse TLS 1.2 ClientHello");
    assert_ne!(
        tls12_err.kind(),
        std::io::ErrorKind::UnexpectedEof,
        "refusal must be a protocol rejection, not EOF"
    );
    assert!(
        matches!(
            tls12_err
                .get_ref()
                .and_then(|e| e.downcast_ref::<rustls::Error>()),
            Some(rustls::Error::PeerIncompatible(_))
        ),
        "expected rustls::Error::PeerIncompatible, got: {tls12_err:?}"
    );

    // 4. Verify live loopback TLS 1.3 handshake negotiates TLSv1_3 + X25519MLKEM768 + empty ALPN.
    let accept_tls13 = tokio::spawn(async move {
        let (sock, _) = listener.accept().await.expect("accept tls13");
        let stream = acceptor.accept(sock).await.expect("server tls13 accept");
        let (_, conn) = stream.get_ref();
        assert_eq!(conn.protocol_version(), Some(ProtocolVersion::TLSv1_3));
        assert!(conn.alpn_protocol().is_none());
        assert_eq!(
            conn.negotiated_key_exchange_group().map(|g| g.name()),
            Some(NamedGroup::X25519MLKEM768),
            "must negotiate hybrid PQ X25519MLKEM768 when both peers support it"
        );
        let suite = conn
            .negotiated_cipher_suite()
            .expect("negotiated cipher suite")
            .suite();
        assert!(
            matches!(
                suite,
                CipherSuite::TLS13_AES_256_GCM_SHA384
                    | CipherSuite::TLS13_AES_128_GCM_SHA256
                    | CipherSuite::TLS13_CHACHA20_POLY1305_SHA256
            ),
            "unexpected negotiated TLS 1.3 suite: {suite:?}"
        );
    });

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_chain[0].clone()).expect("add leaf root");
    let client_cfg = rustls::ClientConfig::builder_with_provider(Arc::new(tls_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(client_cfg));
    let tcp = TcpStream::connect(addr).await.expect("connect tls13");
    let tls_stream = connector
        .connect(
            rustls_pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .expect("client tls13 handshake");
    let (_, cli_conn) = tls_stream.get_ref();
    assert_eq!(cli_conn.protocol_version(), Some(ProtocolVersion::TLSv1_3));
    assert!(cli_conn.alpn_protocol().is_none());
    accept_tls13.await.expect("join tls13 accept");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn screen_share_routes_through_extension_dispatcher_before_builtin_fallback() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use noxa_netproto::{
        MSG_MEDIA_CONTROL_SAVED, MSG_SCREEN_SHARE, MediaControlSaved, ScreenShare,
    };
    use noxa_server::{DispatchError, ExtensionDispatcher, MediaExtension};

    struct SpyMediaDispatcher {
        inner: Arc<MediaExtension>,
        screen_share_calls: AtomicUsize,
        delegate: bool,
    }

    #[async_trait]
    impl ExtensionDispatcher for SpyMediaDispatcher {
        async fn dispatch(
            &self,
            server: &TcpServer,
            client: &Arc<Client>,
            msg_type: MessageType,
            frame: &Frame,
        ) -> Result<bool, DispatchError> {
            if msg_type == MSG_SCREEN_SHARE {
                self.screen_share_calls.fetch_add(1, Ordering::SeqCst);
                if !self.delegate {
                    return Ok(false);
                }
            }
            self.inner.dispatch(server, client, msg_type, frame).await
        }
    }

    let make_case = |delegate: bool| {
        let sm = Arc::new(StateManager::new());
        sm.add_channel(Channel {
            channel_id: 1,
            name: "Lobby".to_owned(),
            ..Default::default()
        });
        let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
        let media_ext = MediaExtension::builder().build();
        let spy = Arc::new(SpyMediaDispatcher {
            inner: media_ext,
            screen_share_calls: AtomicUsize::new(0),
            delegate,
        });
        let authority = Arc::new(StaticRoleAuthority::new(RolePolicy {
            revision: 1,
            owner_id: 1,
            everyone_id: 1,
            roles: vec![Role {
                id: 1,
                name: "@everyone".to_owned(),
                permissions: vec![
                    Capability::VIEW_CHANNEL,
                    Capability::CONNECT,
                    Capability::SHARE_SCREEN,
                ],
                ..Default::default()
            }],
            channels: vec![ChannelPolicy {
                channel_id: 1,
                ..Default::default()
            }],
            ..Default::default()
        }));
        let srv = TcpServer::new(
            Config::default(),
            Deps {
                state: Some(Arc::clone(&sm)),
                broadcast: Some(bc),
                authority: Some(authority),
                extension_dispatcher: Some(Arc::clone(&spy) as Arc<dyn ExtensionDispatcher>),
                ..Deps::default()
            },
        );
        let (cli_rd, srv_wr) = duplex(65536);
        let client = Client::new(
            "c-ss".to_owned(),
            "127.0.0.1:4100".to_owned(),
            false,
            String::new(),
            "tcp",
            Some(Box::new(srv_wr)),
        );
        client.set_identity("uid-ss", "Sharer", 2, false);
        sm.add_client(noxa_state::Client {
            client_id: "c-ss".to_owned(),
            user_id: 2,
            unique_id: "uid-ss".to_owned(),
            nickname: "Sharer".to_owned(),
            channel_id: 1,
            ..Default::default()
        });
        (srv, sm, spy, client, cli_rd)
    };

    // 1. With MediaExtension handling MSG_SCREEN_SHARE, extension dispatcher runs first.
    let (srv, sm, spy, client, mut cli_rd) = make_case(true);
    let ss_frame = encode(
        MSG_SCREEN_SHARE,
        &ScreenShare {
            active: true,
            max_height: 1080,
            ack_requested: true,
        },
    )
    .unwrap();
    srv.dispatch(&client, &ss_frame)
        .await
        .expect("dispatch via MediaExtension");
    assert_eq!(
        spy.screen_share_calls.load(Ordering::SeqCst),
        1,
        "MSG_SCREEN_SHARE must be routed to extension_dispatcher first"
    );
    assert!(sm.get_client("c-ss").unwrap().sharing);
    let ack_frame = recv_frame(&mut cli_rd).await;
    assert_eq!(ack_frame.msg_type, MSG_MEDIA_CONTROL_SAVED.raw());
    let ack: MediaControlSaved = decode(Some(&ack_frame)).unwrap();
    assert_eq!(ack.operation, MSG_SCREEN_SHARE);
    assert!(ack.active);
    assert_eq!(ack.max_height, 1080);

    // 2. When extension_dispatcher returns Ok(false), dispatch falls back to built-in handler.
    let (srv2, sm2, spy2, client2, mut cli_rd2) = make_case(false);
    srv2.dispatch(&client2, &ss_frame)
        .await
        .expect("fallback dispatch to built-in handle_screen_share");
    assert_eq!(spy2.screen_share_calls.load(Ordering::SeqCst), 1);
    assert!(sm2.get_client("c-ss").unwrap().sharing);
    let ack_frame2 = recv_frame(&mut cli_rd2).await;
    assert_eq!(ack_frame2.msg_type, MSG_MEDIA_CONTROL_SAVED.raw());
}

#[tokio::test]
async fn finish_auth_rejects_cleanly_when_authority_unavailable() {
    use noxa_authorization::Error as AuthzError;
    use noxa_server::RoleAuthorityBackend;

    struct UnavailableAuthority;

    #[async_trait]
    impl RoleAuthorityBackend for UnavailableAuthority {
        fn evaluator(&self) -> Result<noxa_authorization::RoleEvaluator, AuthzError> {
            Err(AuthzError::Unavailable(Some("policy poisoned".to_owned())))
        }
        async fn refresh_if_changed(
            &self,
            _user_id: i64,
            _no_live_session: bool,
        ) -> Result<(), AuthzError> {
            Ok(())
        }
    }

    let sm = Arc::new(StateManager::new());
    let bc = Broadcaster::new(Some(Arc::clone(&sm)), Observers::default());
    let mut cfg = Config::default();
    cfg.allow_anonymous = true;
    let srv = TcpServer::new(
        cfg,
        Deps {
            state: Some(Arc::clone(&sm)),
            broadcast: Some(bc),
            auth: Some(Arc::new(InMemoryAuth::new())),
            authority: Some(Arc::new(UnavailableAuthority)),
            ..Deps::default()
        },
    );

    let (mut cli_rd, srv_wr) = duplex(65536);
    let client = Client::new(
        "c-authz-down".to_owned(),
        "127.0.0.1:4101".to_owned(),
        false,
        String::new(),
        "tcp",
        Some(Box::new(srv_wr)),
    );
    let auth_frame = encode(
        MSG_AUTHENTICATE,
        &Authenticate {
            nickname: "Daniel".to_owned(),
            anonymous: true,
            authorization_models: vec![AUTHORIZATION_MODEL_ROLES_V1.to_owned()],
            client_version: "0.7.1".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    srv.dispatch(&client, &auth_frame)
        .await
        .expect("dispatch returns clean AuthResponse rejection");

    let resp_frame = recv_frame(&mut cli_rd).await;
    assert_eq!(resp_frame.msg_type, MSG_AUTH_RESPONSE.raw());
    let resp: AuthResponse = decode(Some(&resp_frame)).unwrap();
    assert!(
        !resp.ok,
        "must NOT send AuthResponse ok=true when authority is unavailable"
    );
    assert_eq!(resp.reason, "internal error");
    assert!(
        sm.get_client("c-authz-down").is_none(),
        "must NOT publish a zombie session into StateManager when authority is unavailable"
    );
}

#[tokio::test]
async fn a_resumed_session_keeps_counting_its_moderation() {
    let sm = Arc::new(StateManager::new());
    let srv = TcpServer::new(
        Config::default(),
        Deps {
            state: Some(Arc::clone(&sm)),
            ..Deps::default()
        },
    );
    let session = || {
        let client = Client::new(
            "c-1".into(),
            "127.0.0.1:4000".into(),
            false,
            String::new(),
            "tcp",
            None,
        );
        client.set_identity("uid-1", "One", 7, false);
        sm.add_client(noxa_state::Client {
            client_id: "c-1".into(),
            user_id: 7,
            unique_id: "uid-1".into(),
            nickname: "One".into(),
            ..Default::default()
        });
        client
    };
    let old = session();
    let set = |muted, deafened| sm.set_server_voice_state("c-1", muted, deafened).unwrap();
    set(None, Some(true));
    let seen = set(None, Some(false));
    assert_eq!(seen.voice_revision, 2);

    let now = Time::from_unix(1_700_000_000, 0);
    let store = srv.resume_store();
    store.set_clock(Some(Arc::new(move || now)));
    let token = store.issue(&old, "uid-1", "uid-1|pk");
    assert_eq!(
        srv.park_session(&old, &seen, DEPARTURE_UPDATING, false, now),
        DEPARTURE_UPDATING
    );
    store.claim(&token, "uid-1|pk").unwrap();
    let parked = store.take_parked("c-1").unwrap();
    sm.remove_client("c-1");
    let new = session();
    srv.restore_resumed_session(&new, &parked.parked.unwrap(), false, None)
        .await;

    let muted = set(Some(true), None);
    assert!(muted.server_muted && !muted.server_deafened);
    assert!(muted.voice_revision > seen.voice_revision);
}
