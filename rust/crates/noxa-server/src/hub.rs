//! Core control-channel hub (`TcpServer` / `Server`), per-connection `Client`
//! state, role-filtered snapshots, broadcast writer, disconnect cleanup, and
//! acknowledgement write helpers (port of `tcp.go`, `handlers.go`,
//! `acknowledgements.go`, `bot_account.go`, `role_snapshot.go`, and
//! `role_delivery.go`).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_auth::{LoginFailureLimiter, LoginFailureLimiterConfig, source_address_key};
use noxa_authorization::{Capability, Error as AuthzError, Reason, RoleEvaluator};
use noxa_broadcast::{
    ChannelAccess, ChannelNode, ClientInfo, RoleAppearance, TreeSnapshot, build_snapshot,
};
use noxa_config::Config;
use noxa_gocompat_time::Time;
use noxa_metrics::{Noop as NoopMetrics, Sink as MetricsSink};
use noxa_netproto::{
    CONTROL_CLOSE_SHUTDOWN, CONTROL_CLOSE_WRITE_TIMEOUT, ControlCloseReason,
    DEPARTURE_RECONNECTING, DEPARTURE_UPDATING, Error as WireError, FAST_HEARTBEAT_TIMEOUT, Frame,
    FrameError, GOODBYE_REASON_UPDATE, Goodbye, MSG_ERROR, MSG_EVENT, MSG_SNAPSHOT, MessageType,
    PowChallenge, VoiceTelemetry, WireEncode, encode,
};
use noxa_tlscert::Certificate as TlsCertificate;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncWrite;
use tokio::sync::watch;

use crate::budget::{
    DEFAULT_GUEST_SESSIONS_PER_ADDRESS, MAX_PREAUTH_AUTH_REQUESTS, PreauthAdmission,
    SessionRequestBudget,
};
use crate::config_overview::{
    EVENT_NICKNAME_CHANGED, EVENT_SHUTDOWN_SCHEDULED, SPEECH_SYNTHESIS_BURST,
    SPEECH_SYNTHESIS_WINDOW,
};
use crate::deps::{Deps, RoleAuthorityBackend, RolePolicyLease};
use crate::devices::{DeviceLinks, DeviceSessionIndex};
use crate::e2e_handlers::{KEY_LOOKUP_WINDOW, KEY_LOOKUPS_PER_WINDOW};
use crate::olm::{MediaSeatTracker, OlmBudgets, OlmDoorbells};
use crate::passkeys::PasskeyCeremony;
use crate::presence::{
    EVENT_POKE, EVENT_STATUS_CHANGED, PRESENCE_UPDATE_WINDOW, PokeTracker, PresenceTracker,
    classify_departure_reason, updating_ghost,
};
use crate::push_extras::PushState;
use crate::role_reconcile::OwnChannelMoveTracker;
use crate::session_resume::{
    DEFAULT_HANDOVER_COMMIT_WINDOW, DEFAULT_HANDOVER_STANDBY_WINDOW, EVENT_STREAM_WATCH_RESUME,
    HandoverStandby, ResumeStore,
};
use crate::shield::{IngressShield, PowState, audit_with_detail};
use crate::sync_utils::{ContextMutex, SlidingRateLimiter, VerifiedSecrets};
use crate::transport::write_frame_async;

// --- Error codes sent in MsgError frames (tcp.go) ---

pub const ERR_CODE_UNKNOWN: u16 = 1;
pub const ERR_CODE_MALFORMED: u16 = 2;
pub const ERR_CODE_NOT_AUTHENTICATED: u16 = 3;
pub const ERR_CODE_PERMISSION_DENIED: u16 = 4;
pub const ERR_CODE_UNAVAILABLE: u16 = 5;
pub const ERR_CODE_NOT_FOUND: u16 = 6;
pub const ERR_CODE_CONFLICT: u16 = 7;

// --- Broadcast event types (handlers.go) ---

pub const EVENT_USER_JOINED: &str = "user_joined";
pub const EVENT_USER_LEFT: &str = "user_left";
pub const EVENT_USER_MOVED: &str = "user_moved";
pub const EVENT_CHANNEL_CREATED: &str = "channel_created";
pub const EVENT_CHANNEL_DELETED: &str = "channel_deleted";
pub const EVENT_KICKED: &str = "kicked";
pub const EVENT_CHAT: &str = "chat";
pub const EVENT_CHANNEL_UPDATED: &str = "channel_updated";
pub const EVENT_ANNOUNCEMENT: &str = "announcement";

/// Global chat scope ID (`0`).
pub const GLOBAL_CHAT_SCOPE: i64 = 0;

/// Internal queue envelope for channel-scoped role deliveries.
pub const ROLE_CHANNEL_DELIVERY: &str = "_role_channel_delivery";

/// Internal queue envelope triggering a fresh filtered snapshot resync.
pub const ROLE_RESYNC_DELIVERY: &str = "_role_resync";
pub const ROLE_RESYNC_PAYLOAD: &str = r#"{"type":"_role_resync"}"#;

/// Per-write ceiling in role mode (5 seconds).
pub const ROLE_WRITE_CEILING: Duration = Duration::from_secs(5);

/// Short write ceiling while holding `role_metadata_mu` (1500 ms).
pub const METADATA_WRITE_CEILING: Duration = Duration::from_millis(1500);

/// Committed reply write ceiling (5 seconds, `acknowledgements.go`).
pub const COMMITTED_REPLY_TIMEOUT: Duration = Duration::from_secs(5);

/// How long clients stay connected while the role policy cannot be read. They
/// are closed between one and two times this.
const POLICY_OUTAGE_LIMIT: Duration = Duration::from_secs(60);

/// Converts a `SystemTime` to Go's `noxa_gocompat_time::Time`.
#[must_use]
pub fn system_time_to_go(ts: SystemTime) -> Time {
    match ts.duration_since(UNIX_EPOCH) {
        Ok(d) => Time::from_unix(d.as_secs() as i64, i64::from(d.subsec_nanos())),
        Err(e) => {
            let d = e.duration();
            let secs = -(d.as_secs() as i64);
            let nsec = -(i64::from(d.subsec_nanos()));
            Time::from_unix(secs, nsec)
        }
    }
}

/// Folds a new RTT sample into the exponentially weighted moving average
/// (`alpha = 1/8`). The first sample seeds the average (`ewmaRTT` in `tcp.go`).
#[must_use]
pub fn ewma_rtt(prev: i64, sample: i64, known: bool) -> i64 {
    if !known {
        sample
    } else {
        prev * 7 / 8 + sample / 8
    }
}

/// Reports whether a `MsgGoodbye` payload indicates an update restart
/// (`goodbyeIsUpdate` in `tcp.go`).
#[must_use]
pub fn goodbye_is_update(payload: &[u8]) -> bool {
    let frame = Frame::new(noxa_netproto::MSG_GOODBYE.raw(), payload.to_vec());
    noxa_netproto::decode::<Goodbye>(Some(&frame)).is_ok_and(|g| g.reason == GOODBYE_REASON_UPDATE)
}

/// Wraps `payload` in the `{"type": event_type, "data": payload}` envelope
/// matching Go's `eventEnvelope`.
pub fn event_envelope<T: Serialize>(
    event_type: &str,
    payload: &T,
) -> Result<Vec<u8>, serde_json::Error> {
    #[derive(Serialize)]
    struct Envelope<'a, P: Serialize> {
        #[serde(rename = "type")]
        kind: &'a str,
        data: &'a P,
    }
    serde_json::to_vec(&Envelope {
        kind: event_type,
        data: payload,
    })
}

/// Generates a short random `"c-<16hex>"` client identifier (`newClientID` in `tcp.go`).
#[must_use]
pub fn new_client_id() -> String {
    let mut b = [0u8; 8];
    if getrandom::fill(&mut b).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_nanos();
        return format!("c-{nanos:x}");
    }
    format!("c-{}", hex::encode(b))
}

/// Broadcast payload for `user_joined`, `user_left`, and `user_moved`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserEvent {
    pub client_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unique_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub nickname: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub channel_id: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub from_channel_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub by_client_id: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub on_mobile: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub media_device: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub presence_token: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reconnected: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub returned: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub resumed: bool,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Error returned by frame dispatch (`dispatch` in `tcp.go`).
#[derive(Debug)]
pub enum DispatchError {
    Write(FrameError),
    WriteTimeout,
    RefusedShuttingDown,
    IngressShieldRejected,
    HandoverUnavailable,
    AuthBudgetExhausted,
    Protocol(String),
}

impl fmt::Display for DispatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Write(err) => write!(f, "write frame: {err}"),
            Self::WriteTimeout => f.write_str("write frame timed out"),
            Self::RefusedShuttingDown => f.write_str("server is shutting down"),
            Self::IngressShieldRejected => f.write_str("ingress shield rejected the connection"),
            Self::HandoverUnavailable => f.write_str(noxa_netproto::REASON_HANDOVER_UNAVAILABLE),
            Self::AuthBudgetExhausted => f.write_str("authentication request budget exhausted"),
            Self::Protocol(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for DispatchError {}

/// Snapshot of client I/O and RTT stats (`clientStats` in `tcp.go`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClientStats {
    pub bytes_in: i64,
    pub bytes_out: i64,
    pub rtt_ns: i64,
    pub rtt_known: bool,
}

pub(crate) struct OverviewSample {
    pub rtt_ns: i64,
    pub rtt_known: bool,
    pub rtt_observed_at: Option<SystemTime>,
    pub voice_telemetry: Option<VoiceTelemetry>,
    pub voice_telemetry_at: Option<SystemTime>,
    pub voice_telemetry_mono: Option<Instant>,
    pub voice_telemetry_epoch: u64,
}

type BoxedAsyncWrite = Box<dyn AsyncWrite + Unpin + Send>;

#[derive(Debug)]
struct ClientMutable {
    id: String,
    username: String,
    unique_id: String,
    user_id: i64,
    authed: bool,
    revoked: bool,
    disconnect_cleaned: bool,
    extension_disconnect_cleaned: bool,
    bot: bool,
    authorization_model: String,
    rules_pending: bool,
    auth_requests: usize,
    client_version: String,
    hide_lobby_presence: bool,
    last_active: SystemTime,
    bytes_in: i64,
    bytes_out: i64,
    last_ping_at: Option<Instant>,
    rtt_ns: i64,
    rtt_observed_at: Option<SystemTime>,
    rtt_known: bool,
    voice_telemetry: Option<VoiceTelemetry>,
    voice_telemetry_at: Option<SystemTime>,
    voice_telemetry_mono: Option<Instant>,
    voice_telemetry_epoch: u64,
    challenge: Option<Vec<u8>>,
    challenge_uid: String,
    challenge_nick: String,
    challenge_exp: Option<SystemTime>,
    x25519_key: String,
    dm_key_record: String,
    verified_guest_key: String,
    auth_signing_key: String,
    auth_key_proven: bool,
    device_id: String,
    device_index_detached: bool,
    passkey: Option<PasskeyCeremony>,
    input_at: Option<Instant>,
    web_hidden: bool,
    resume_offer: String,
    announces_resume: bool,
    handover: Option<HandoverStandby>,
    announces_goodbye: bool,
    announces_fast_hb: bool,
    pow: PowState,
    close_cause: Option<ControlCloseReason>,
    read_close: Option<ControlCloseReason>,
    /// Digest of the snapshot that was queued last.
    last_snapshot_digest: Option<[u8; 32]>,
}

/// Connected control-channel client session (`Client` in `tcp.go`).
pub struct Client {
    me: Weak<Client>,
    remote_addr: String,
    remote_ip: String,
    remote_addr_fn: Option<Arc<dyn Fn() -> SocketAddr + Send + Sync>>,
    web_transport: bool,
    web_origin: String,
    transport_label: &'static str,
    mono_epoch: Instant,
    read_wait_since_ns: AtomicI64,
    fast_heartbeat: AtomicBool,
    resync_pending: AtomicBool,
    said_goodbye: AtomicBool,
    updating: AtomicBool,
    replaced: AtomicBool,
    resume_takeover: AtomicBool,
    close_tx: watch::Sender<bool>,
    gone_tx: watch::Sender<bool>,
    request_budget: SessionRequestBudget,
    pub(crate) wmu: ContextMutex,
    replies_queued: AtomicBool,
    queued_bytes: AtomicUsize,
    writer: tokio::sync::Mutex<Option<BoxedAsyncWrite>>,
    role_action_mu: Arc<tokio::sync::RwLock<()>>,
    /// The packet side of `role_action_mu`. Media packets try this fence only,
    /// so requests that hold or wait for `role_action_mu` never drop voice.
    /// Never take it without `role_action_mu`.
    media_fence: tokio::sync::RwLock<()>,
    state: RwLock<ClientMutable>,
}

impl Client {
    /// Creates a new unauthenticated `Client` backed by an async write half.
    pub fn new(
        id: String,
        remote_addr: String,
        web_transport: bool,
        web_origin: String,
        transport_label: &'static str,
        writer: Option<BoxedAsyncWrite>,
    ) -> Arc<Self> {
        Self::new_with_remote_addr_fn(
            id,
            remote_addr,
            None,
            web_transport,
            web_origin,
            transport_label,
            writer,
        )
    }

    /// Creates a new unauthenticated `Client` with an optional live remote
    /// address callback (used by QUIC so `remote_addr()` and `remote_ip()`
    /// track connection migration).
    pub(crate) fn new_with_remote_addr_fn(
        id: String,
        remote_addr: String,
        remote_addr_fn: Option<Arc<dyn Fn() -> SocketAddr + Send + Sync>>,
        web_transport: bool,
        web_origin: String,
        transport_label: &'static str,
        writer: Option<BoxedAsyncWrite>,
    ) -> Arc<Self> {
        let remote_ip = noxa_auth::host_only(&remote_addr).to_string();
        let (close_tx, _) = watch::channel(false);
        let (gone_tx, _) = watch::channel(false);
        let client = Arc::new_cyclic(|me| Self {
            me: me.clone(),
            remote_addr,
            remote_ip,
            remote_addr_fn,
            web_transport,
            web_origin,
            transport_label,
            mono_epoch: Instant::now(),
            read_wait_since_ns: AtomicI64::new(1),
            fast_heartbeat: AtomicBool::new(false),
            resync_pending: AtomicBool::new(false),
            said_goodbye: AtomicBool::new(false),
            updating: AtomicBool::new(false),
            replaced: AtomicBool::new(false),
            resume_takeover: AtomicBool::new(false),
            close_tx,
            gone_tx,
            request_budget: SessionRequestBudget::new(),
            wmu: ContextMutex::new(),
            replies_queued: AtomicBool::new(false),
            queued_bytes: AtomicUsize::new(0),
            writer: tokio::sync::Mutex::new(writer),
            role_action_mu: Arc::new(tokio::sync::RwLock::new(())),
            media_fence: tokio::sync::RwLock::new(()),
            state: RwLock::new(ClientMutable {
                id,
                username: String::new(),
                unique_id: String::new(),
                user_id: 0,
                authed: false,
                revoked: false,
                disconnect_cleaned: false,
                extension_disconnect_cleaned: false,
                bot: false,
                authorization_model: String::new(),
                rules_pending: false,
                auth_requests: 0,
                client_version: String::new(),
                hide_lobby_presence: false,
                last_active: SystemTime::now(),
                bytes_in: 0,
                bytes_out: 0,
                last_ping_at: None,
                rtt_ns: 0,
                rtt_observed_at: None,
                rtt_known: false,
                voice_telemetry: None,
                voice_telemetry_at: None,
                voice_telemetry_mono: None,
                voice_telemetry_epoch: 0,
                challenge: None,
                challenge_uid: String::new(),
                challenge_nick: String::new(),
                challenge_exp: None,
                x25519_key: String::new(),
                dm_key_record: String::new(),
                verified_guest_key: String::new(),
                auth_signing_key: String::new(),
                auth_key_proven: false,
                device_id: String::new(),
                device_index_detached: false,
                passkey: None,
                input_at: None,
                web_hidden: false,
                resume_offer: String::new(),
                announces_resume: false,
                handover: None,
                announces_goodbye: false,
                announces_fast_hb: false,
                pow: PowState::default(),
                close_cause: None,
                read_close: None,
                last_snapshot_digest: None,
            }),
        });
        client.note_read_wait();
        client
    }

    #[must_use]
    pub fn id(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .id
            .clone()
    }

    pub(crate) fn set_id(&self, id: String) {
        self.state.write().unwrap_or_else(|e| e.into_inner()).id = id;
    }

    #[must_use]
    pub fn remote_addr(&self) -> String {
        if let Some(ref f) = self.remote_addr_fn {
            return f().to_string();
        }
        self.remote_addr.clone()
    }

    #[must_use]
    pub fn remote_ip(&self) -> String {
        if let Some(ref f) = self.remote_addr_fn {
            return f().ip().to_string();
        }
        self.remote_ip.clone()
    }

    #[must_use]
    pub fn is_web_transport(&self) -> bool {
        self.web_transport
    }

    #[must_use]
    pub fn web_origin(&self) -> String {
        self.web_origin.clone()
    }

    #[must_use]
    pub fn transport_label(&self) -> &'static str {
        self.transport_label
    }

    #[must_use]
    pub fn is_authed(&self) -> bool {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.authed && !st.revoked
    }

    #[must_use]
    pub fn session_revoked(&self) -> bool {
        self.state.read().unwrap_or_else(|e| e.into_inner()).revoked
    }

    pub fn revoke_session(&self) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .revoked = true;
    }

    #[must_use]
    pub fn needs_disconnect_cleanup(&self) -> bool {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.authed && !st.disconnect_cleaned
    }

    pub fn mark_disconnect_cleaned(&self) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .disconnect_cleaned = true;
    }

    /// Claims one-shot extension disconnect cleanup for an authenticated
    /// session so extension-owned peers and private calls are still torn down
    /// when moderation removal already marked core disconnect cleanup complete.
    #[must_use]
    pub fn claim_extension_disconnect_cleanup(&self) -> bool {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if !st.authed || st.extension_disconnect_cleaned {
            return false;
        }
        st.extension_disconnect_cleaned = true;
        true
    }

    pub fn set_identity(&self, unique_id: &str, nickname: &str, user_id: i64, bot: bool) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.unique_id = unique_id.to_string();
        st.username = nickname.to_string();
        st.user_id = user_id;
        st.bot = user_id != 0 && bot;
        st.authed = true;
    }

    #[must_use]
    pub fn nickname(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .username
            .clone()
    }

    pub fn set_nickname(&self, nickname: &str) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .username = nickname.to_string();
    }

    #[must_use]
    pub fn user_id(&self) -> i64 {
        self.state.read().unwrap_or_else(|e| e.into_inner()).user_id
    }

    #[must_use]
    pub fn unique_id(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .unique_id
            .clone()
    }

    #[must_use]
    pub fn is_bot(&self) -> bool {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.user_id != 0 && st.bot
    }

    pub fn set_x25519(&self, key: &str) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .x25519_key = key.to_string();
    }

    #[must_use]
    pub fn x25519(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .x25519_key
            .clone()
    }

    pub fn note_received(&self, payload_bytes: usize) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.last_active = SystemTime::now();
        st.bytes_in += payload_bytes as i64;
    }

    #[must_use]
    pub fn last_activity(&self) -> SystemTime {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .last_active
    }

    pub fn note_sent(&self, payload_bytes: usize) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .bytes_out += payload_bytes as i64;
    }

    pub fn note_ping_sent(&self) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .last_ping_at = Some(Instant::now());
    }

    pub fn note_pong(&self) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let Some(sent_at) = st.last_ping_at else {
            return;
        };
        let sample = sent_at.elapsed().as_nanos() as i64;
        st.rtt_ns = ewma_rtt(st.rtt_ns, sample, st.rtt_known);
        st.rtt_known = true;
        st.rtt_observed_at = Some(SystemTime::now());
    }

    /// Records a voice telemetry sample (used by `server_overview`).
    pub fn set_voice_telemetry(&self, report: VoiceTelemetry, channel_epoch: u64, at: SystemTime) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.voice_telemetry = Some(report);
        st.voice_telemetry_at = Some(at);
        st.voice_telemetry_mono = Some(Instant::now());
        st.voice_telemetry_epoch = channel_epoch;
    }

    #[must_use]
    pub fn stats(&self) -> ClientStats {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        ClientStats {
            bytes_in: st.bytes_in,
            bytes_out: st.bytes_out,
            rtt_ns: st.rtt_ns,
            rtt_known: st.rtt_known,
        }
    }

    pub(crate) fn overview_sample(&self) -> OverviewSample {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        OverviewSample {
            rtt_ns: st.rtt_ns,
            rtt_known: st.rtt_known,
            rtt_observed_at: st.rtt_observed_at,
            voice_telemetry: st.voice_telemetry.clone(),
            voice_telemetry_at: st.voice_telemetry_at,
            voice_telemetry_mono: st.voice_telemetry_mono,
            voice_telemetry_epoch: st.voice_telemetry_epoch,
        }
    }

    pub fn set_challenge(
        &self,
        unique_id: String,
        nickname: String,
        challenge: Vec<u8>,
        expires: SystemTime,
    ) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.challenge_uid = unique_id;
        st.challenge_nick = nickname;
        st.challenge = Some(challenge);
        st.challenge_exp = Some(expires);
    }

    pub fn take_challenge(&self, unique_id: &str) -> Option<(Vec<u8>, String)> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let exp = st.challenge_exp?;
        if SystemTime::now() > exp {
            return None;
        }
        if !unique_id.is_empty() && st.challenge_uid != unique_id {
            return None;
        }
        let ch = st.challenge.take()?;
        let nick = std::mem::take(&mut st.challenge_nick);
        st.challenge_uid.clear();
        st.challenge_exp = None;
        Some((ch, nick))
    }

    pub fn begin_authorization_negotiation(&self, model: &str) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.authorization_model = model.to_string();
        st.challenge = None;
        st.challenge_uid.clear();
        st.challenge_nick.clear();
        st.challenge_exp = None;
    }

    #[must_use]
    pub fn negotiated_authorization_model(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .authorization_model
            .clone()
    }

    pub fn set_auth_metadata(
        &self,
        client_version: &str,
        announces_goodbye: bool,
        announces_fast_hb: bool,
        hide_lobby_presence: bool,
    ) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.client_version = client_version.to_string();
        st.announces_goodbye = announces_goodbye;
        st.announces_fast_hb = announces_fast_hb;
        st.hide_lobby_presence = hide_lobby_presence;
    }

    #[must_use]
    pub fn client_version(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .client_version
            .clone()
    }

    #[must_use]
    pub fn hide_lobby_presence(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .hide_lobby_presence
    }

    pub fn set_auth_signing_key(&self, key: String, proven: bool) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.auth_signing_key = key;
        st.auth_key_proven = proven;
    }

    #[must_use]
    pub fn auth_signing_key(&self) -> (String, bool) {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        (st.auth_signing_key.clone(), st.auth_key_proven)
    }

    /// Returns the proven signing key of this session, or `""`.
    #[must_use]
    pub fn session_key(&self) -> String {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if st.auth_key_proven {
            st.auth_signing_key.clone()
        } else {
            String::new()
        }
    }

    /// Returns the session's identity signing key (authenticated key if present,
    /// otherwise verified guest key), matching Go's `Client.sessionKey()`.
    #[must_use]
    pub fn device_session_key(&self) -> String {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if !st.auth_signing_key.is_empty() {
            st.auth_signing_key.clone()
        } else {
            st.verified_guest_key.clone()
        }
    }

    /// Reports whether the session proved possession of its identity key
    /// (`Client.keyProven()` in `devices.go`).
    #[must_use]
    pub fn key_proven(&self) -> bool {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.auth_signing_key.is_empty() || st.auth_key_proven
    }

    pub fn set_verified_guest_key(&self, key: String) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .verified_guest_key = key;
    }

    #[must_use]
    pub fn verified_guest_key(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .verified_guest_key
            .clone()
    }

    pub fn set_dm_key_record(&self, record: String) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .dm_key_record = record;
    }

    #[must_use]
    pub fn dm_key_record(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .dm_key_record
            .clone()
    }

    pub fn set_device_id(&self, id: &str) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .device_id = id.to_string();
    }

    pub(crate) fn set_device_id_indexed(self: &Arc<Self>, id: &str, index: &DeviceSessionIndex) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let old = std::mem::replace(&mut st.device_id, id.to_string());
        if !st.device_index_detached && old != id {
            index.move_client_with_id(self, &st.id, &old, id);
        }
    }

    pub(crate) fn attach_device_index(self: &Arc<Self>, index: &DeviceSessionIndex) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.device_index_detached = false;
        if !st.device_id.is_empty() {
            index.move_client_with_id(self, &st.id, "", &st.device_id);
        }
    }

    pub(crate) fn detach_device_index(&self, index: &DeviceSessionIndex) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.device_index_detached = true;
        if !st.device_id.is_empty() {
            index.remove_client_id(&st.device_id, &st.id);
        }
    }

    #[must_use]
    pub fn device_id(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .device_id
            .clone()
    }

    #[must_use]
    pub fn current_device_id(&self) -> String {
        self.device_id()
    }

    pub fn set_passkey_ceremony(&self, ceremony: Option<PasskeyCeremony>) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .passkey = ceremony;
    }

    pub fn take_passkey_ceremony(&self, action: &str) -> Option<PasskeyCeremony> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let ceremony = st.passkey.take()?;
        if ceremony.action == action {
            Some(ceremony)
        } else {
            None
        }
    }

    #[must_use]
    pub fn passkey_login_deadline(&self) -> Option<SystemTime> {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        st.passkey
            .as_ref()
            .filter(|c| c.action == noxa_netproto::DEVICE_ACTION_PASSKEY_LOGIN_FINISH)
            .map(|c| c.expires)
    }

    pub fn note_desktop_input(&self, at: Instant) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .input_at = Some(at);
    }

    #[must_use]
    pub fn last_input_at(&self) -> Option<Instant> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .input_at
    }

    pub fn set_web_hidden(&self, hidden: bool) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .web_hidden = hidden;
    }

    #[must_use]
    pub fn web_hidden(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .web_hidden
    }
    /// Identifies one device of an account across sessions (`presenceSessionKey`).
    #[must_use]
    pub fn presence_session_key(&self) -> (String, bool) {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        if st.unique_id.is_empty() {
            return (String::new(), false);
        }
        let device = if !st.device_id.is_empty() {
            &st.device_id
        } else {
            &st.auth_signing_key
        };
        (format!("{}|{device}", st.unique_id), !device.is_empty())
    }

    pub fn increment_auth_requests(&self) -> bool {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.auth_requests += 1;
        st.auth_requests > MAX_PREAUTH_AUTH_REQUESTS
    }

    pub fn allow_request(&self, mt: MessageType, now: Time) -> bool {
        self.request_budget.allow(mt, now)
    }

    #[must_use]
    pub fn rules_blocked(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rules_pending
    }

    pub fn set_rules_pending(&self, pending: bool) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .rules_pending = pending;
    }

    // --- PoW state ---

    #[must_use]
    pub fn pow_passed(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pow
            .passed
    }

    #[must_use]
    pub fn pow_login_deadline(&self) -> Option<Time> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .pow
            .window
    }

    pub fn issue_pow_challenge(
        &self,
        difficulty: i64,
        now: Time,
    ) -> Result<PowChallenge, std::io::Error> {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .pow
            .issue(difficulty, now)
    }

    pub fn consume_pow_challenge(&self, prefix: &[u8], nonce: u64, now: Time) -> bool {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .pow
            .consume(prefix, nonce, now)
    }

    // --- Resume & Handover state ---

    pub fn set_resume_offer(&self, token: String, announced: bool) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.resume_offer = token;
        st.announces_resume = announced;
    }

    pub fn take_resume_offer(&self) -> String {
        std::mem::take(
            &mut self
                .state
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .resume_offer,
        )
    }

    #[must_use]
    pub fn resumable(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .announces_resume
    }

    pub fn request_handover(&self, requested: bool) -> bool {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if st.handover.as_ref().is_some_and(|h| h.deadline.is_some()) {
            return false;
        }
        st.handover = if requested {
            Some(HandoverStandby {
                token: String::new(),
                client_id: String::new(),
                identity: crate::auth_handlers::AuthIdentity {
                    unique_id: String::new(),
                    nickname: String::new(),
                    user_id: 0,
                    bot: false,
                    guest: false,
                    custom_name: false,
                },
                deadline: None,
                committing: false,
                slot_held: false,
            })
        } else {
            None
        };
        true
    }

    #[must_use]
    pub fn handover_requested(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .is_some_and(|h| h.deadline.is_none())
    }

    #[must_use]
    pub fn in_handover_standby(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .is_some_and(|h| h.deadline.is_some() && !h.committing)
    }

    #[must_use]
    pub fn handover_token(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .filter(|h| h.committing)
            .map(|h| h.token.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn handover_target(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .filter(|h| h.committing)
            .map(|h| h.client_id.clone())
            .unwrap_or_default()
    }

    #[must_use]
    pub fn handover_committing(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .is_some_and(|h| h.committing)
    }

    #[must_use]
    pub fn handover_deadline(&self) -> Option<SystemTime> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .filter(|h| !h.committing)
            .and_then(|h| h.deadline)
    }

    #[must_use]
    pub fn guest_handover_slot(&self) -> String {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_ref()
            .filter(|h| h.slot_held && h.identity.user_id == 0)
            .map(|h| h.client_id.clone())
            .unwrap_or_default()
    }

    pub fn set_handover_standby(&self, standby: HandoverStandby) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .handover = Some(standby);
    }

    pub fn begin_handover_commit(&self, now: SystemTime) -> (bool, Option<HandoverStandby>) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let Some(h) = st.handover.as_mut() else {
            return (false, None);
        };
        let valid = h.deadline.is_some_and(|d| now < d) && !h.committing;
        if !valid {
            return (true, None);
        }
        h.committing = true;
        (true, Some(h.clone()))
    }

    pub fn set_handover_slot_held(&self, held: bool) {
        if let Some(h) = self
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .as_mut()
        {
            h.slot_held = held;
        }
    }

    pub fn take_handover_slot_held(&self) -> Option<String> {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        let h = st.handover.as_mut()?;
        if !h.slot_held {
            return None;
        }
        h.slot_held = false;
        Some(h.client_id.clone())
    }

    pub fn drop_handover(&self) -> Option<String> {
        let h = self
            .state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .handover
            .take()?;
        h.deadline.map(|_| h.client_id)
    }

    // --- Close & Heartbeat state ---

    pub fn mark_close_cause(&self, reason: ControlCloseReason) {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        if st.close_cause.is_none() {
            st.close_cause = Some(reason);
        }
    }

    #[must_use]
    pub fn close_cause(&self) -> Option<ControlCloseReason> {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .close_cause
    }

    pub fn set_read_close(&self, reason: ControlCloseReason) {
        self.state
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .read_close = Some(reason);
    }

    pub fn mark_goodbye(&self, updating: bool) {
        self.updating.store(updating, Ordering::SeqCst);
        self.said_goodbye.store(true, Ordering::SeqCst);
    }

    pub fn mark_replaced(&self) {
        self.replaced.store(true, Ordering::SeqCst);
    }

    pub fn mark_resume_takeover(&self) {
        self.resume_takeover.store(true, Ordering::SeqCst);
    }

    #[must_use]
    pub fn is_resume_takeover(&self) -> bool {
        self.resume_takeover.load(Ordering::SeqCst)
    }

    #[must_use]
    pub fn departure_reason(&self) -> &'static str {
        let st = self.state.read().unwrap_or_else(|e| e.into_inner());
        classify_departure_reason(
            self.replaced.load(Ordering::SeqCst),
            self.said_goodbye.load(Ordering::SeqCst),
            self.updating.load(Ordering::SeqCst),
            st.announces_goodbye,
            st.read_close,
            st.close_cause,
        )
    }

    pub fn arm_fast_heartbeat_if_announced(&self) {
        if !self.fast_heartbeat.load(Ordering::Relaxed)
            && self.is_authed()
            && !self.in_handover_standby()
        {
            let fast = self
                .state
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .announces_fast_hb;
            self.fast_heartbeat.store(fast, Ordering::SeqCst);
        }
    }

    #[must_use]
    pub fn is_fast_heartbeat(&self) -> bool {
        self.fast_heartbeat.load(Ordering::SeqCst)
    }

    pub fn note_read_wait(&self) {
        let elapsed = self.mono_epoch.elapsed().as_nanos() as i64;
        self.read_wait_since_ns
            .store(elapsed.saturating_add(1), Ordering::SeqCst);
    }

    pub fn clear_read_wait(&self) {
        self.read_wait_since_ns.store(0, Ordering::SeqCst);
    }

    #[must_use]
    pub fn fast_heartbeat_lost(&self) -> Option<Duration> {
        if !self.fast_heartbeat.load(Ordering::SeqCst) {
            return None;
        }
        let since = self.read_wait_since_ns.load(Ordering::SeqCst);
        if since == 0 || self.in_handover_standby() {
            return None;
        }
        let now_ns = self.mono_epoch.elapsed().as_nanos() as i64;
        let idle_ns = now_ns.saturating_sub(since);
        if idle_ns > FAST_HEARTBEAT_TIMEOUT.as_nanos() as i64 {
            Some(Duration::from_nanos(idle_ns as u64))
        } else {
            None
        }
    }

    /// The exclusive member barrier including the packet fence. For every
    /// change to an input of `guard_role_media` (channel, mute, presence, rules).
    pub async fn lock_role_action(
        &self,
    ) -> (
        tokio::sync::RwLockWriteGuard<'_, ()>,
        tokio::sync::RwLockWriteGuard<'_, ()>,
    ) {
        let action = self.role_action_mu.write().await;
        (self.media_fence.write().await, action)
    }

    /// The member barrier for requests that change nothing about live media,
    /// such as file, key and asset requests: voice keeps flowing meanwhile.
    pub async fn lock_role_request(&self) -> tokio::sync::RwLockWriteGuard<'_, ()> {
        self.role_action_mu.write().await
    }

    /// Waits until nothing holds `role_action_mu`. Before `role_metadata_mu` is
    /// taken, so that not everybody waits for this one client's negotiation.
    pub(crate) async fn role_action_free(&self) {
        drop(self.role_action_mu.write().await);
    }

    /// Acquires a shared read fence on `role_action_mu` so concurrent kicks,
    /// bans, moves, and disconnects wait for bounded in-flight operations
    /// (such as one file-transfer chunk authorization step).
    pub async fn read_role_action(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.role_action_mu.read().await
    }

    /// Acquires an owned shared read fence on `role_action_mu` suitable for
    /// holding across synchronous callbacks (such as SFU renegotiation offers).
    pub async fn read_role_action_owned(&self) -> tokio::sync::OwnedRwLockReadGuard<()> {
        Arc::clone(&self.role_action_mu).read_owned().await
    }

    /// Non-blocking shared packet fence for real-time media delivery
    /// (`guard_role_media`), `None` while a move, disconnect, mute, deafen,
    /// kick, or ban holds `lock_role_action()`.
    #[must_use]
    pub fn try_read_media_fence(&self) -> Option<tokio::sync::RwLockReadGuard<'_, ()>> {
        self.media_fence.try_read().ok()
    }

    /// Writes `frame` to the underlying async writer with an optional timeout.
    pub async fn write_frame_with_timeout(
        &self,
        frame: &Frame,
        timeout: Duration,
    ) -> Result<(), DispatchError> {
        if self.is_closed() {
            return Err(DispatchError::Write(FrameError::Closed {
                stage: "writing frame",
            }));
        }
        let mut close_rx = self.close_tx.subscribe();
        let mut guard = self.writer.lock().await;
        if *close_rx.borrow() {
            *guard = None;
            return Err(DispatchError::Write(FrameError::Closed {
                stage: "writing frame",
            }));
        }
        let Some(writer) = guard.as_mut() else {
            return Err(DispatchError::Write(FrameError::Closed {
                stage: "writing frame",
            }));
        };
        let res = tokio::select! {
            _ = close_rx.wait_for(|&c| c) => {
                *guard = None;
                return Err(DispatchError::Write(FrameError::Closed {
                    stage: "writing frame",
                }));
            }
            r = tokio::time::timeout(timeout, write_frame_async(writer, frame)) => r,
        };
        match res {
            Ok(Ok(())) => {
                self.note_sent(frame.payload.len());
                Ok(())
            }
            Ok(Err(err)) => {
                let reason = noxa_netproto::control_write_close_reason(&err);
                tracing::warn!(
                    reason = reason.as_str(),
                    msg_type = %MessageType(frame.msg_type),
                    "write error"
                );
                self.mark_close_cause(reason);
                *guard = None;
                drop(guard);
                self.close_connection();
                Err(DispatchError::Write(err))
            }
            Err(_) => {
                tracing::warn!(
                    reason = CONTROL_CLOSE_WRITE_TIMEOUT.as_str(),
                    msg_type = %MessageType(frame.msg_type),
                    "write error"
                );
                self.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
                *guard = None;
                drop(guard);
                self.close_connection();
                Err(DispatchError::WriteTimeout)
            }
        }
    }

    /// Fixes the frame's place in the write order now and writes it in a task of
    /// its own, so a client that does not read holds up nobody who has the policy
    /// lease or `role_metadata_mu`. The connection is closed when the frame is not
    /// written `ceiling` after this call, or when too much waits already.
    pub(crate) fn queue_frame(&self, frame: Frame, ceiling: Duration) {
        let Some(client) = self.me.upgrade() else {
            return;
        };
        // A large frame counts as a quarter only, so that the tree of a big server
        // and what is sent along with it always fit: at most four of them wait.
        let size = frame
            .payload
            .len()
            .min(noxa_broadcast::CLIENT_BUFFER_BYTES / 4);
        let waiting = self.queued_bytes.fetch_add(size, Ordering::AcqRel);
        if waiting + size > noxa_broadcast::CLIENT_BUFFER_BYTES {
            self.queued_bytes.fetch_sub(size, Ordering::AcqRel);
            self.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
            self.close_connection();
            return;
        }
        let deadline = tokio::time::Instant::now() + ceiling;
        self.replies_queued.store(true, Ordering::Release);
        let turn = self.wmu.queue();
        tokio::spawn(async move {
            if let Ok(_turn) = tokio::time::timeout_at(deadline, turn).await {
                let _ = client
                    .write_frame_with_timeout(
                        &frame,
                        deadline.duration_since(tokio::time::Instant::now()),
                    )
                    .await;
            } else {
                client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
                client.close_connection();
            }
            client.queued_bytes.fetch_sub(size, Ordering::AcqRel);
        });
    }

    pub(crate) fn queue_message<T: WireEncode>(
        &self,
        mt: MessageType,
        msg: &T,
        ceiling: Duration,
    ) -> Result<(), DispatchError> {
        let frame = encode(mt, msg).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        self.queue_frame(frame, ceiling);
        Ok(())
    }

    /// Waits for the queued frames. The read loop does so after each request, or
    /// a client could pile up answers it never reads.
    pub(crate) async fn flush_replies(&self) {
        if self.replies_queued.swap(false, Ordering::AcqRel) {
            self.wmu.queue().await;
        }
    }

    /// Signals connection close so the read loop, ping loop, and writer exit promptly.
    /// Drops the underlying write half immediately if it is not currently locked.
    pub fn close_connection(&self) {
        let _ = self.close_tx.send_replace(true);
        if let Ok(mut guard) = self.writer.try_lock() {
            *guard = None;
        }
    }

    /// Explicitly drops the underlying write half during transport teardown so
    /// sockets close immediately even when a parked `ResumeEntry` retains `Arc<Client>`.
    pub async fn drop_writer(&self) {
        let mut guard = self.writer.lock().await;
        *guard = None;
    }

    #[must_use]
    pub fn is_closed(&self) -> bool {
        *self.close_tx.borrow()
    }

    pub(crate) fn subscribe_closed(&self) -> watch::Receiver<bool> {
        self.close_tx.subscribe()
    }

    pub async fn wait_closed(&self) {
        let mut rx = self.close_tx.subscribe();
        let _ = rx.wait_for(|&closed| closed).await;
    }

    pub fn mark_gone(&self) {
        let _ = self.gone_tx.send_replace(true);
    }

    pub async fn wait_gone(&self) {
        let mut rx = self.gone_tx.subscribe();
        let _ = rx.wait_for(|&gone| gone).await;
    }

    /// Remembers the snapshot the client gets next; `false` when it is the one it
    /// got last. Call it under the lock that also covers the place in the write
    /// order. A frame that is not written ends the connection or is followed by a
    /// full snapshot, so the digest needs no confirmation.
    pub(crate) fn record_snapshot_digest(&self, digest: [u8; 32]) -> bool {
        let mut st = self.state.write().unwrap_or_else(|e| e.into_inner());
        st.last_snapshot_digest.replace(digest) != Some(digest)
    }
}

// --- Lifecycle & Server Hub ---

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LifecycleState {
    New,
    Starting,
    Running,
    Stopping,
    Stopped,
}

pub(crate) struct LifecycleInner {
    pub state: LifecycleState,
    pub local_addr: Option<std::net::SocketAddr>,
    pub quic_local_addr: Option<std::net::SocketAddr>,
    pub tls_fingerprint: String,
    pub tls_cert: Option<Arc<TlsCertificate>>,
    pub active_conns: usize,
}

/// Guard tracking an in-flight asynchronous shield transition audit task.
pub(crate) struct ShieldAuditGuard {
    pending: Arc<watch::Sender<usize>>,
}

impl Drop for ShieldAuditGuard {
    fn drop(&mut self) {
        self.pending.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Core TCP/TLS control-channel server (`TCPServer` in `tcp.go`).
pub struct TcpServer {
    self_weak: OnceLock<Weak<TcpServer>>,
    pub(crate) cfg: RwLock<Config>,
    pub(crate) deps: Deps,
    pub(crate) config_save_mu: ContextMutex,
    pub(crate) server_text_mu: ContextMutex,
    pub(crate) role_metadata_mu: Arc<tokio::sync::Mutex<()>>,
    pub(crate) shield: IngressShield,
    pub(crate) presence: PresenceTracker,
    pub own_moves: OwnChannelMoveTracker,
    pub(crate) resume: ResumeStore,
    pub(crate) pokes: PokeTracker,
    pub(crate) login_limiter: Arc<LoginFailureLimiter>,
    pub(crate) verified_secrets: VerifiedSecrets,
    pub(crate) chat_rate: SlidingRateLimiter,
    pub(crate) key_lookup_rate: SlidingRateLimiter,
    pub(crate) speech_synth_rate: SlidingRateLimiter,
    pub(crate) links: DeviceLinks,
    pub(crate) device_sessions: DeviceSessionIndex,
    pub(crate) rot_pending: Arc<Mutex<HashSet<i64>>>,
    pub(crate) olm_budget: OlmBudgets,
    pub(crate) olm_doorbell: OlmDoorbells,
    pub(crate) media_seats: MediaSeatTracker,
    pub(crate) push: PushState,
    pub(crate) preauth: Arc<PreauthAdmission>,
    pub(crate) started_at: Instant,
    pub(crate) shutdown_at_nanos: AtomicI64,
    pub(crate) lifecycle: Mutex<LifecycleInner>,
    pub(crate) started_tx: watch::Sender<bool>,
    pub(crate) stop_tx: watch::Sender<bool>,
    pub(crate) conn_stop_tx: watch::Sender<bool>,
    pub(crate) active_conns_tx: watch::Sender<usize>,
    pub(crate) clients: RwLock<HashMap<String, Arc<Client>>>,
    pub(crate) handover_reserved: Mutex<HashMap<String, usize>>,
    pub(crate) handover_standby_window: Mutex<Duration>,
    pub(crate) handover_commit_window: Mutex<Duration>,
    pub(crate) server_short_version_override: RwLock<Option<String>>,
    shield_audits_pending: Arc<watch::Sender<usize>>,
}

/// Alias matching the workspace naming (`Server`).
pub type Server = TcpServer;

impl TcpServer {
    /// Constructs a new `TcpServer` wired to `cfg` and `deps`.
    /// Binding happens lazily in [`Self::start`].
    #[must_use]
    pub fn new(cfg: Config, deps: Deps) -> Arc<Self> {
        let login_limiter = deps
            .login_limiter
            .clone()
            .unwrap_or_else(|| LoginFailureLimiter::new(LoginFailureLimiterConfig::default()));
        let chat_rate_msgs = usize::try_from(cfg.chat_rate_msgs).unwrap_or(0);
        let chat_rate_window =
            Duration::from_secs(u64::try_from(cfg.chat_rate_window_seconds).unwrap_or(0));
        let (started_tx, _) = watch::channel(false);
        let (stop_tx, _) = watch::channel(false);
        let (conn_stop_tx, _) = watch::channel(false);
        let (active_conns_tx, _) = watch::channel(0usize);
        let (shield_audits_tx, _) = watch::channel(0usize);

        let server = Arc::new(Self {
            self_weak: OnceLock::new(),
            cfg: RwLock::new(cfg),
            deps,
            config_save_mu: ContextMutex::new(),
            server_text_mu: ContextMutex::new(),
            role_metadata_mu: Arc::new(tokio::sync::Mutex::new(())),
            shield: IngressShield::new(),
            presence: PresenceTracker::new(),
            own_moves: OwnChannelMoveTracker::new(),
            resume: ResumeStore::new(),
            pokes: PokeTracker::new(),
            login_limiter,
            verified_secrets: VerifiedSecrets::new(),
            chat_rate: SlidingRateLimiter::new(chat_rate_msgs, chat_rate_window),
            key_lookup_rate: SlidingRateLimiter::new(KEY_LOOKUPS_PER_WINDOW, KEY_LOOKUP_WINDOW),
            speech_synth_rate: SlidingRateLimiter::new(
                SPEECH_SYNTHESIS_BURST,
                SPEECH_SYNTHESIS_WINDOW,
            ),
            links: DeviceLinks::new(),
            device_sessions: DeviceSessionIndex::new(),
            rot_pending: Arc::new(Mutex::new(HashSet::new())),
            olm_budget: OlmBudgets::new(),
            olm_doorbell: OlmDoorbells::new(),
            media_seats: MediaSeatTracker::new(),
            push: PushState::new(),
            preauth: Arc::new(PreauthAdmission::default()),
            started_at: Instant::now(),
            shutdown_at_nanos: AtomicI64::new(0),
            lifecycle: Mutex::new(LifecycleInner {
                state: LifecycleState::New,
                local_addr: None,
                quic_local_addr: None,
                tls_fingerprint: String::new(),
                tls_cert: None,
                active_conns: 0,
            }),
            started_tx,
            stop_tx,
            conn_stop_tx,
            active_conns_tx,
            clients: RwLock::new(HashMap::new()),
            handover_reserved: Mutex::new(HashMap::new()),
            handover_standby_window: Mutex::new(DEFAULT_HANDOVER_STANDBY_WINDOW),
            handover_commit_window: Mutex::new(DEFAULT_HANDOVER_COMMIT_WINDOW),
            server_short_version_override: RwLock::new(None),
            shield_audits_pending: Arc::new(shield_audits_tx),
        });
        let _ = server.self_weak.set(Arc::downgrade(&server));

        if let Some(bc) = server.deps.broadcast.as_ref() {
            let weak = Arc::downgrade(&server);
            bc.set_overflow_handler(Some(Arc::new(move |client_id: &str| {
                if let Some(srv) = weak.upgrade() {
                    srv.close_overflowed_client(client_id);
                }
            })));
            if server.deps.authority.is_some() {
                let weak_resync = Arc::downgrade(&server);
                bc.set_resync_handler(
                    Some(Arc::new(move |client_id: &str| {
                        if let Some(srv) = weak_resync.upgrade() {
                            srv.request_resync(client_id);
                        }
                    })),
                    Some(Arc::new(snapshot_recovers)),
                );
            }
        }
        server
    }

    /// Overrides the server short version string used for client minimum checks
    /// (useful for deterministic golden and unit tests).
    pub fn set_server_short_version(&self, version: Option<String>) {
        *self
            .server_short_version_override
            .write()
            .unwrap_or_else(|e| e.into_inner()) = version;
    }

    pub(crate) fn self_arc(&self) -> Option<Arc<Self>> {
        self.self_weak.get().and_then(Weak::upgrade)
    }

    #[must_use]
    pub fn server_short_version(&self) -> String {
        self.server_short_version_override
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .unwrap_or_else(|| noxa_version::Metadata::default().short())
    }

    /// Overrides update handover windows (for tests).
    pub fn set_handover_windows(&self, standby: Duration, commit: Duration) {
        *self
            .handover_standby_window
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = standby;
        *self
            .handover_commit_window
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = commit;
    }

    #[must_use]
    pub fn handover_standby_window(&self) -> Duration {
        *self
            .handover_standby_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[must_use]
    pub fn handover_commit_window(&self) -> Duration {
        *self
            .handover_commit_window
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Installs pre-generated TLS certificate material before [`Self::start`].
    pub fn use_tls_material(&self, cert: TlsCertificate, fingerprint: String) {
        let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        lc.tls_cert = Some(Arc::new(cert));
        lc.tls_fingerprint = fingerprint;
    }

    /// Returns the SHA-256 fingerprint of the control-channel certificate, or `""`.
    #[must_use]
    pub fn tls_fingerprint(&self) -> String {
        self.lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .tls_fingerprint
            .clone()
    }

    /// Returns the bound TCP listener address once [`Self::start`] binds.
    #[must_use]
    pub fn local_addr(&self) -> Option<std::net::SocketAddr> {
        self.lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .local_addr
    }

    /// Returns the bound QUIC control listener address while running.
    #[must_use]
    pub fn quic_local_addr(&self) -> Option<std::net::SocketAddr> {
        self.lifecycle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .quic_local_addr
    }

    /// Reports whether [`Self::shutdown`] has started stopping the server.
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        *self.stop_tx.borrow()
    }

    /// Waits until the TCP listener is bound (or shutdown starts).
    pub async fn wait_started(&self) {
        let mut started_rx = self.started_tx.subscribe();
        let mut stop_rx = self.stop_tx.subscribe();
        tokio::select! {
            _ = started_rx.wait_for(|&s| s) => {}
            _ = stop_rx.wait_for(|&s| s) => {}
        }
    }

    /// Reports whether `client` is an authenticated bot account (`bot_account.go`).
    #[must_use]
    pub fn client_is_bot(&self, client: &Client) -> bool {
        client.is_bot()
    }

    /// Accesses the server's pre-auth admission tracker.
    #[must_use]
    pub fn preauth_admission(&self) -> &Arc<PreauthAdmission> {
        &self.preauth
    }

    /// Accesses the server's resume store (for tests and inspection).
    #[must_use]
    pub fn resume_store(&self) -> &ResumeStore {
        &self.resume
    }

    /// Accesses the server's presence tracker (for tests and inspection).
    #[must_use]
    pub fn presence_tracker(&self) -> &PresenceTracker {
        &self.presence
    }

    /// Accesses the server's dependencies.
    #[must_use]
    pub fn deps(&self) -> &Deps {
        &self.deps
    }

    pub(crate) fn weak_self(&self) -> Option<Weak<TcpServer>> {
        self.self_weak.get().cloned()
    }

    /// Accesses the Web Push state (for tests and inspection).
    #[must_use]
    pub fn push_state(&self) -> &PushState {
        &self.push
    }

    /// Accesses the pending device links registry (for tests and inspection).
    #[must_use]
    pub fn device_links(&self) -> &DeviceLinks {
        &self.links
    }

    /// Accesses the live device session index (for tests and inspection).
    #[must_use]
    pub fn device_sessions(&self) -> &DeviceSessionIndex {
        &self.device_sessions
    }

    /// Accesses the encrypted voice media seat tracker (for Wave 6D and tests).
    #[must_use]
    pub fn media_seats(&self) -> &MediaSeatTracker {
        &self.media_seats
    }

    /// Returns the metrics sink, or a no-op sink when none is wired.
    #[must_use]
    pub fn metrics_sink(&self) -> Arc<dyn MetricsSink> {
        self.deps
            .metrics
            .clone()
            .unwrap_or_else(|| Arc::new(NoopMetrics))
    }

    pub(crate) fn shield_audit_tracker(&self) -> ShieldAuditGuard {
        self.shield_audits_pending.send_modify(|n| *n += 1);
        ShieldAuditGuard {
            pending: Arc::clone(&self.shield_audits_pending),
        }
    }

    pub(crate) async fn drain_shield_audits(&self, timeout: Duration) {
        let mut rx = self.shield_audits_pending.subscribe();
        let _ = tokio::time::timeout(timeout, rx.wait_for(|&n| n == 0)).await;
    }

    // --- Client registry helpers ---

    pub(crate) fn register_client(&self, client: &Arc<Client>) {
        self.clients
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(client.id(), Arc::clone(client));
        client.attach_device_index(&self.device_sessions);
    }

    pub(crate) fn unregister_client(&self, client: &Arc<Client>) {
        client.detach_device_index(&self.device_sessions);
        let mut map = self.clients.write().unwrap_or_else(|e| e.into_inner());
        let cid = client.id();
        if map.get(&cid).is_some_and(|c| Arc::ptr_eq(c, client)) {
            map.remove(&cid);
        }
    }

    #[must_use]
    pub fn client_by_id(&self, id: &str) -> Option<Arc<Client>> {
        self.clients
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    #[must_use]
    pub fn client_by_unique_id(&self, unique_id: &str) -> Option<Arc<Client>> {
        self.clients
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .find(|c| c.unique_id() == unique_id)
            .cloned()
    }

    #[must_use]
    pub fn all_clients(&self) -> Vec<Arc<Client>> {
        self.clients
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }

    #[must_use]
    pub fn client_count(&self) -> usize {
        self.clients.read().unwrap_or_else(|e| e.into_inner()).len()
    }

    #[must_use]
    pub fn authenticated_client_count(&self) -> usize {
        self.clients
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|c| c.is_authed())
            .count()
    }

    pub(crate) fn upgrade_self(&self) -> Option<Arc<Self>> {
        self.self_weak.get().and_then(Weak::upgrade)
    }

    pub(crate) fn no_live_member_session(&self, user_id: i64) -> bool {
        !self
            .clients
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|c| c.is_authed() && c.user_id() == user_id)
    }

    pub(crate) fn adopt_client_id(&self, client: &Arc<Client>, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        let current = client.id();
        if current == id {
            return true;
        }
        let mut map = self.clients.write().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(id) {
            return false;
        }
        if map.get(&current).is_some_and(|c| Arc::ptr_eq(c, client)) {
            map.remove(&current);
        }
        client.set_id(id.to_string());
        map.insert(id.to_string(), Arc::clone(client));
        true
    }

    pub(crate) fn reserve_handover_slot(&self, client_id: &str) {
        let mut reserved = self
            .handover_reserved
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *reserved.entry(client_id.to_string()).or_insert(0) += 1;
    }

    pub(crate) fn release_handover_slot(&self, client: &Client) {
        if let Some(id) = client.take_handover_slot_held() {
            let mut reserved = self
                .handover_reserved
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(count) = reserved.get_mut(&id) {
                if *count <= 1 {
                    reserved.remove(&id);
                } else {
                    *count -= 1;
                }
            }
        }
    }

    #[must_use]
    pub fn session_count(&self, excluding: &str) -> usize {
        let mut ids = HashSet::new();
        {
            let map = self.clients.read().unwrap_or_else(|e| e.into_inner());
            for (id, c) in map.iter() {
                if c.is_authed() {
                    ids.insert(id.clone());
                }
            }
        }
        {
            let reserved = self
                .handover_reserved
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            for id in reserved.keys() {
                ids.insert(id.clone());
            }
        }
        if !excluding.is_empty() {
            ids.remove(excluding);
        }
        ids.len()
    }

    #[must_use]
    pub fn guest_sessions_per_address(&self) -> usize {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        if cfg.web.ws_connections_per_ip > 0 {
            cfg.web.ws_connections_per_ip as usize
        } else {
            DEFAULT_GUEST_SESSIONS_PER_ADDRESS
        }
    }

    #[must_use]
    pub fn guest_sessions_from(&self, self_client: &Client) -> usize {
        let source = source_address_key(&self_client.remote_ip());
        let excluding = self_client.handover_target();
        let self_id = self_client.id();
        let mut sessions = HashSet::new();
        let map = self.clients.read().unwrap_or_else(|e| e.into_inner());
        for (id, c) in map.iter() {
            if *id == self_id
                || (!excluding.is_empty() && *id == excluding)
                || source_address_key(&c.remote_ip()) != source
            {
                continue;
            }
            let target = c.guest_handover_slot();
            if !target.is_empty() && target != excluding {
                sessions.insert(target);
            } else if c.is_authed() && c.user_id() == 0 {
                sessions.insert(id.clone());
            }
        }
        sessions.len()
    }

    // --- Role & Audit helpers ---

    pub(crate) fn role_evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        let authority: &Arc<dyn RoleAuthorityBackend> = self
            .deps
            .authority
            .as_ref()
            .ok_or(AuthzError::Unavailable(None))?;
        authority.evaluator()
    }

    pub(crate) fn try_role_evaluator(&self) -> Result<RoleEvaluator, AuthzError> {
        let authority: &Arc<dyn RoleAuthorityBackend> = self
            .deps
            .authority
            .as_ref()
            .ok_or(AuthzError::Unavailable(None))?;
        authority.try_evaluator()
    }

    pub(crate) fn require_role_session(
        &self,
        client: &Client,
    ) -> Result<RoleEvaluator, AuthzError> {
        let evaluator = self.role_evaluator()?;
        if client.session_revoked() {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(evaluator)
    }

    /// Waits for a running policy change and keeps the next one out while the
    /// lease lives. Take it before `role_metadata_mu`, never twice.
    pub(crate) async fn lease_role_session(
        &self,
        client: &Client,
    ) -> Result<RolePolicyLease, AuthzError> {
        let authority = self
            .deps
            .authority
            .as_ref()
            .ok_or(AuthzError::Unavailable(None))?;
        let lease = authority.acquire_shared_policy_lease().await?;
        if client.session_revoked() {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(lease)
    }

    /// Waits until the policy is there again. Closes the client and returns
    /// `None` when that takes too long, at a random moment so that not everybody
    /// reconnects at once. (Go skipped the event and the client missed it.)
    pub(crate) async fn lease_when_available(&self, client: &Client) -> Option<RolePolicyLease> {
        let mut spread = [0u8; 2];
        let _ = getrandom::fill(&mut spread);
        let patience = POLICY_OUTAGE_LIMIT
            + POLICY_OUTAGE_LIMIT.mul_f64(f64::from(u16::from_le_bytes(spread)) / 65536.0);
        let give_up = tokio::time::Instant::now() + patience;
        loop {
            // A waiting lease must not outlast the patience, or everybody
            // would leave together when its own limit passes.
            match tokio::time::timeout_at(give_up, self.lease_role_session(client)).await {
                Ok(Ok(policy)) => return Some(policy),
                _ if client.is_closed() || self.is_stopping() => return None,
                // `timeout_at` lets an answer that is there at once pass.
                Ok(Err(AuthzError::DeadlineExceeded | AuthzError::Unavailable(_)))
                    if tokio::time::Instant::now() < give_up =>
                {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Ok(Err(_)) | Err(_) => {
                    self.close_overflowed_client(&client.id());
                    return None;
                }
            }
        }
    }

    pub(crate) fn require_role_access(
        &self,
        client: &Client,
        channel_id: i64,
        capability: &Capability,
    ) -> Result<RoleEvaluator, AuthzError> {
        let evaluator = self.require_role_session(client)?;
        if !evaluator
            .evaluate(client.user_id(), channel_id, capability)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(evaluator)
    }

    pub(crate) async fn send_role_error(
        &self,
        client: &Client,
        origin: MessageType,
        err: AuthzError,
    ) -> Result<(), DispatchError> {
        match err {
            AuthzError::RoleForbidden => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "permission denied",
                )
                .await
            }
            AuthzError::RoleInvalid(msg) => {
                let text = msg.map_or_else(|| "invalid request".to_string(), |e| e.to_string());
                self.send_error_for(client, origin, ERR_CODE_MALFORMED, &text)
                    .await
            }
            _ => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "authorization service unavailable",
                )
                .await
            }
        }
    }

    pub(crate) async fn audit(&self, actor: &str, action: &str, target: &str, detail: &str) {
        if let Some(store) = self.deps.audit.as_ref() {
            audit_with_detail(store, actor, action, target, detail, &[]).await;
        }
    }

    /// Reads a server setting as text, decrypting the sealed ones
    /// (`serverSetting` and `serverSettingPlain` in `chatx.go`).
    pub async fn server_setting_plain(&self, key: &str) -> Option<String> {
        let settings = self.deps.settings.as_ref()?;
        let (val, key_id) = settings.get_server_setting(key).await.ok()?;
        if key_id == 0 {
            return Some(val);
        }
        let keys = self.deps.chat_keys.as_ref()?;
        keys.open(GLOBAL_CHAT_SCOPE, key_id, &val).await.ok()
    }

    /// Returns a sealed setting `(ciphertext, key_id)` under the current global
    /// generation, sealing it again when it is older or still plain text
    /// (`serverSettingSealed` in `chatx.go`). A client only holds the current
    /// generation when it signs in, and plain text is never handed out.
    pub async fn server_setting_sealed(&self, key: &str) -> Option<(String, u32)> {
        let settings = self.deps.settings.as_ref()?;
        let _guard = self
            .server_text_mu
            .lock_timeout(Duration::from_secs(5))
            .await?;
        let (val, key_id) = settings.get_server_setting(key).await.ok()?;
        if val.is_empty() {
            return None;
        }
        let keys = self.deps.chat_keys.as_ref()?;
        let (current_id, _) = keys.current(GLOBAL_CHAT_SCOPE).await.ok()?;
        if key_id == current_id {
            return Some((val, key_id));
        }
        let plain = if key_id == 0 {
            val
        } else {
            keys.open(GLOBAL_CHAT_SCOPE, key_id, &val).await.ok()?
        };
        let (id, sealed) = keys.seal(GLOBAL_CHAT_SCOPE, &plain).await.ok()?;
        if let Err(err) = settings.set_server_setting(key, &sealed, id).await {
            tracing::warn!(key, error = %err, "persisting re-sealed server setting failed");
        }
        Some((sealed, id))
    }

    // --- Framing & Acknowledgement Write Helpers (tcp.go + acknowledgements.go) ---

    pub async fn write_message<T: WireEncode>(
        &self,
        client: &Client,
        mt: MessageType,
        msg: &T,
    ) -> Result<(), DispatchError> {
        let frame = encode(mt, msg).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        self.write_frame_with_ceiling(client, &frame, ROLE_WRITE_CEILING)
            .await
    }

    /// Queues a small reply; safe under the policy lease and `role_metadata_mu`.
    pub async fn write_metadata_reply<T: WireEncode>(
        &self,
        client: &Client,
        mt: MessageType,
        msg: &T,
    ) -> Result<(), DispatchError> {
        client.queue_message(mt, msg, METADATA_WRITE_CEILING)
    }

    /// Sends what the client may only see with `capability`, checked again after
    /// the work for it: the right may have been taken away meanwhile.
    pub(crate) async fn write_if_allowed<T: WireEncode>(
        &self,
        client: &Client,
        origin: MessageType,
        channel_id: i64,
        capability: &Capability,
        mt: MessageType,
        msg: &T,
    ) -> Result<(), DispatchError> {
        let frame = encode(mt, msg).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        let turn = match self.lease_role_session(client).await {
            Ok(policy)
                if [capability, &Capability::VIEW_CHANNEL].iter().all(|c| {
                    policy
                        .evaluator
                        .evaluate(client.user_id(), channel_id, c)
                        .allowed
                }) =>
            {
                Ok(client.wmu.queue())
            }
            Ok(_) => Err(AuthzError::RoleForbidden),
            Err(err) => Err(err),
        };
        match turn {
            Ok(turn) => {
                let deadline = tokio::time::Instant::now() + ROLE_WRITE_CEILING;
                let Ok(_turn) = tokio::time::timeout_at(deadline, turn).await else {
                    client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
                    client.close_connection();
                    return Err(DispatchError::WriteTimeout);
                };
                let left = deadline.duration_since(tokio::time::Instant::now());
                client.write_frame_with_timeout(&frame, left).await
            }
            Err(err) => self.send_role_error(client, origin, err).await,
        }
    }

    pub async fn write_committed_reply<T: WireEncode>(
        &self,
        client: &Client,
        mt: MessageType,
        msg: &T,
    ) -> Result<(), DispatchError> {
        let frame = encode(mt, msg).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        self.write_frame_with_ceiling(client, &frame, COMMITTED_REPLY_TIMEOUT)
            .await
    }

    pub async fn write_frame_with_ceiling(
        &self,
        client: &Client,
        frame: &Frame,
        ceiling: Duration,
    ) -> Result<(), DispatchError> {
        let deadline = Instant::now() + ceiling;
        let Some(_guard) = client.wmu.lock_timeout(ceiling).await else {
            client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
            client.close_connection();
            return Err(DispatchError::WriteTimeout);
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
            client.close_connection();
            return Err(DispatchError::WriteTimeout);
        }
        client.write_frame_with_timeout(frame, remaining).await
    }

    pub async fn send_error_for(
        &self,
        client: &Client,
        origin: MessageType,
        code: u16,
        message: &str,
    ) -> Result<(), DispatchError> {
        let err = WireError {
            code,
            message: message.to_string(),
            origin_type: origin.raw(),
            ..Default::default()
        };
        client.queue_message(MSG_ERROR, &err, ROLE_WRITE_CEILING)
    }

    pub async fn send_metadata_error_for(
        &self,
        client: &Client,
        origin: MessageType,
        code: u16,
        message: &str,
    ) -> Result<(), DispatchError> {
        self.write_metadata_reply(
            client,
            MSG_ERROR,
            &WireError {
                code,
                message: message.to_string(),
                origin_type: origin.raw(),
                ..Default::default()
            },
        )
        .await
    }

    // --- Snapshots & Broadcasts (handlers.go + role_snapshot.go + role_delivery.go) ---

    /// Builds a role-filtered channel-tree snapshot for `(actor_id, unique_id)`.
    #[must_use]
    pub fn build_role_snapshot(
        &self,
        evaluator: &RoleEvaluator,
        actor_id: i64,
        unique_id: &str,
    ) -> TreeSnapshot {
        let started = Instant::now();
        let Some(sm) = self.deps.state.as_ref() else {
            return TreeSnapshot::default();
        };
        let show_stats = evaluator
            .evaluate(actor_id, 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed;
        let mut snapshot = build_snapshot(Some(sm), show_stats, unique_id);
        let authority = evaluator.evaluate(actor_id, 0, &Capability::ADMINISTRATOR);
        snapshot.can_set_invisible = authority.allowed;
        snapshot.can_view_audit_log = evaluator
            .evaluate(actor_id, 0, &Capability::VIEW_AUDIT_LOG)
            .allowed;
        snapshot.own_authority = match authority.reason {
            Reason::Owner => "owner".to_string(),
            Reason::Administrator => "administrator".to_string(),
            _ if actor_id == 0 => "guest".to_string(),
            _ => "member".to_string(),
        };

        let decorate_members =
            |members: &mut [ClientInfo], role_icons: &mut BTreeMap<i64, String>| {
                for member in members.iter_mut() {
                    let roles: Vec<RoleAppearance> = evaluator
                        .member_appearance(member.user_id)
                        .into_iter()
                        .map(RoleAppearance::from)
                        .collect();
                    for role in &roles {
                        let img = evaluator.role_image(role.id);
                        if !img.is_empty() {
                            role_icons.insert(role.id, img.to_string());
                        }
                    }
                    member.roles = roles;
                    member.priority_speaker = member.priority_speaker
                        && member.channel_id > 0
                        && evaluator
                            .evaluate(
                                member.user_id,
                                member.channel_id,
                                &Capability::PRIORITY_SPEAKER,
                            )
                            .allowed;
                    member.sharing = member.sharing
                        && member.channel_id > 0
                        && evaluator
                            .evaluate(member.user_id, member.channel_id, &Capability::SHARE_SCREEN)
                            .allowed;
                    if !show_stats && member.unique_id != unique_id {
                        member.connected_at = None;
                    }
                }
            };

        let mut role_icons = BTreeMap::new();
        decorate_members(&mut snapshot.unassigned_clients, &mut role_icons);

        struct VisitCtx<'a, F> {
            actor_id: i64,
            evaluator: &'a RoleEvaluator,
            decorate_members: &'a F,
            role_icons: BTreeMap<i64, String>,
            total_channels: usize,
            total_clients: usize,
            roots: Vec<ChannelNode>,
        }

        fn visit<F>(
            mut node: ChannelNode,
            visible_parent: Option<i64>,
            ctx: &mut VisitCtx<'_, F>,
        ) -> Option<ChannelNode>
        where
            F: Fn(&mut [ClientInfo], &mut BTreeMap<i64, String>),
        {
            let children = std::mem::take(&mut node.children);
            let ch_id = node.channel.channel_id;
            if ctx
                .evaluator
                .evaluate(ctx.actor_id, ch_id, &Capability::VIEW_CHANNEL)
                .allowed
            {
                let mut member_count = 0i64;
                let mut guest_count = 0i64;
                for m in &node.clients {
                    if m.user_id > 0 {
                        member_count += 1;
                    } else {
                        guest_count += 1;
                    }
                }
                node.access = Some(ChannelAccess {
                    can_manage_voice_queue: ctx
                        .evaluator
                        .evaluate(ctx.actor_id, ch_id, &Capability::MUTE_MEMBERS)
                        .allowed,
                    restricted: !ctx
                        .evaluator
                        .evaluate(0, ch_id, &Capability::VIEW_CHANNEL)
                        .allowed
                        || !ctx
                            .evaluator
                            .evaluate(0, ch_id, &Capability::CONNECT)
                            .allowed,
                    can_connect: ctx
                        .evaluator
                        .evaluate(ctx.actor_id, ch_id, &Capability::CONNECT)
                        .allowed,
                    can_manage_access: ctx.actor_id > 0
                        && ctx
                            .evaluator
                            .evaluate(ctx.actor_id, ch_id, &Capability::MANAGE_CHANNEL_ACCESS)
                            .allowed,
                    member_count,
                    guest_count,
                });
                (ctx.decorate_members)(&mut node.clients, &mut ctx.role_icons);
                ctx.total_channels += 1;
                ctx.total_clients += node.clients.len();
                node.channel.client_count = node.clients.len() as i64;
                node.channel.parent_id = visible_parent.unwrap_or(0);
                for child in children {
                    if let Some(vis_child) = visit(child, Some(ch_id), ctx) {
                        node.children.push(vis_child);
                    }
                }
                if visible_parent.is_none() {
                    ctx.roots.push(node);
                    None
                } else {
                    Some(node)
                }
            } else {
                for child in children {
                    let _ = visit(child, None, ctx);
                }
                None
            }
        }

        let mut visit_ctx = VisitCtx {
            actor_id,
            evaluator,
            decorate_members: &decorate_members,
            role_icons,
            total_channels: 0,
            total_clients: snapshot.unassigned_clients.len(),
            roots: Vec::new(),
        };

        let orig_roots = std::mem::take(&mut snapshot.root_channels);
        for root in orig_roots {
            let _ = visit(root, None, &mut visit_ctx);
        }
        snapshot.root_channels = visit_ctx.roots;
        snapshot.role_icons = visit_ctx.role_icons;
        snapshot.total_channels = visit_ctx.total_channels;
        snapshot.total_clients = visit_ctx.total_clients;

        if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
            ext.decorate_snapshot(&mut snapshot);
        }

        if let Some(obs) = self.deps.observe_snapshot.as_ref() {
            obs(started.elapsed());
        }
        snapshot
    }

    /// Sends the current channel-tree snapshot to `client` as `MsgSnapshot`.
    pub async fn send_snapshot(&self, client: &Client) -> Result<(), DispatchError> {
        let Some(sm) = self.deps.state.as_ref() else {
            return Ok(());
        };
        let _meta = self.role_metadata_mu.lock().await;
        let mut snapshot = if self.deps.authority.is_some() {
            let evaluator = self
                .require_role_session(client)
                .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            self.build_decorated_role_snapshot(client, &evaluator)
        } else {
            build_snapshot(Some(sm), true, &client.unique_id())
        };
        let payload =
            serde_json::to_vec(&snapshot).map_err(|e| DispatchError::Protocol(e.to_string()))?;
        let digest = snapshot_digest(&mut snapshot);
        let frame = Frame::new(MSG_SNAPSHOT.raw(), payload);
        client.record_snapshot_digest(digest);
        client.queue_frame(frame, METADATA_WRITE_CEILING);
        Ok(())
    }

    /// Broadcasts `payload` wrapped as `event_type` to all registered clients.
    pub fn broadcast_event<T: Serialize>(&self, event_type: &str, payload: &T) {
        let Some(bc) = self.deps.broadcast.as_ref() else {
            return;
        };
        let raw = match serde_json::to_vec(payload) {
            Ok(raw) => raw,
            Err(err) => {
                tracing::error!(event_type, error = %err, "failed to marshal event payload");
                return;
            }
        };
        bc.broadcast_event(event_type, &raw);
    }

    /// Broadcasts a membership event with the member's committed presence token,
    /// the same one role-filtered snapshots carry.
    pub fn broadcast_user_event(&self, event_type: &str, event: &UserEvent) {
        let token = self
            .deps
            .state
            .as_ref()
            .and_then(|sm| sm.get_client(&event.client_id))
            .map(|c| c.presence_token);
        match token {
            Some(presence_token) => self.broadcast_event(
                event_type,
                &UserEvent {
                    presence_token,
                    ..event.clone()
                },
            ),
            None => self.broadcast_event(event_type, event),
        }
    }

    /// Sends an invisible member's event only to sessions allowed to see it.
    pub fn broadcast_to_admins<T: Serialize>(
        &self,
        event_type: &str,
        payload: &T,
        unique_id: &str,
        evaluator: Option<&RoleEvaluator>,
    ) {
        let Some(bc) = self.deps.broadcast.as_ref() else {
            return;
        };
        if self.deps.authority.is_none() {
            self.broadcast_event(event_type, payload);
            return;
        }
        let Ok(raw) = event_envelope(event_type, payload) else {
            return;
        };
        let owned_eval;
        let eval = match evaluator {
            Some(e) => e,
            None => match self.role_evaluator() {
                Ok(e) => {
                    owned_eval = e;
                    &owned_eval
                }
                Err(_) => return,
            },
        };
        for c in self.all_clients() {
            if !c.is_authed() {
                continue;
            }
            if c.unique_id() == unique_id
                || eval
                    .evaluate(c.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                    .allowed
            {
                let _ = bc.broadcast_to_client(&c.id(), &raw);
            }
        }
    }

    pub(crate) fn close_overflowed_client(&self, client_id: &str) {
        if let Some(client) = self.client_by_id(client_id) {
            tracing::warn!(
                client_id,
                "closing a client that fell behind its broadcast queue"
            );
            client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
            client.close_connection();
        }
    }

    pub(crate) fn request_resync(&self, client_id: &str) {
        let Some(client) = self.client_by_id(client_id) else {
            return;
        };
        let Some(bc) = self.deps.broadcast.as_ref() else {
            return;
        };
        if client
            .resync_pending
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return;
        }
        if bc
            .broadcast_to_client(client_id, ROLE_RESYNC_PAYLOAD.as_bytes())
            .is_err()
        {
            client.resync_pending.store(false, Ordering::SeqCst);
        }
    }

    pub(crate) fn spawn_broadcast_writer(
        &self,
        client: Arc<Client>,
        mut rx: noxa_broadcast::Receiver,
    ) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = self.self_weak.get().cloned().unwrap_or_default();
        let role_mode = self.deps.authority.is_some();
        handle.spawn(async move {
            let mut close_rx = client.subscribe_closed();
            let mut next: Option<noxa_broadcast::Payload> = None;
            loop {
                if *close_rx.borrow() {
                    return;
                }
                let payload = match next.take() {
                    Some(p) => p,
                    None => {
                        tokio::select! {
                            _ = close_rx.wait_for(|&c| c) => return,
                            item = rx.recv() => match item {
                                Some(p) => p,
                                None => return,
                            },
                        }
                    }
                };
                if *close_rx.borrow() {
                    return;
                }
                if let Some(srv) = weak.upgrade()
                    && let Some(ext) = srv.deps.extension_dispatcher.as_ref()
                {
                    match ext.intercept_broadcast(&srv, &client, &payload).await {
                        Ok(true) => continue,
                        Ok(false) => {}
                        Err(_) => {
                            client.close_connection();
                            return;
                        }
                    }
                }
                if !role_mode {
                    // Legacy / no-authority mode: deliver every queued event in order without
                    // coalescing or discarding consecutive structural events.
                    let frame = Frame::new(MSG_EVENT.raw(), payload.to_vec());
                    let deadline = Instant::now() + ROLE_WRITE_CEILING;
                    let Some(_guard) = client.wmu.lock_timeout(ROLE_WRITE_CEILING).await else {
                        client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
                        client.close_connection();
                        return;
                    };
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero()
                        || client
                            .write_frame_with_timeout(&frame, remaining)
                            .await
                            .is_err()
                    {
                        client.mark_close_cause(CONTROL_CLOSE_WRITE_TIMEOUT);
                        client.close_connection();
                        return;
                    }
                    continue;
                }

                let cid = client.id();
                // Coalesce consecutive structural events in role mode (each becomes a fresh snapshot).
                if structural_payload(&cid, &payload) {
                    while let Ok(peeked) = rx.try_recv() {
                        if !structural_payload(&cid, &peeked) {
                            next = Some(peeked);
                            break;
                        }
                    }
                }
                let Some(srv) = weak.upgrade() else {
                    return;
                };
                if !srv
                    .deliver_role_broadcast_from_writer(&client, &payload)
                    .await
                {
                    return;
                }
            }
        });
    }

    /// Evaluates, filters, and writes one queued role-mode broadcast payload.
    /// Returns `true` to continue pumping, or `false` to exit the writer task.
    async fn deliver_role_broadcast_from_writer(&self, client: &Client, payload: &[u8]) -> bool {
        let is_resync = payload == ROLE_RESYNC_PAYLOAD.as_bytes();
        if is_resync {
            client.resync_pending.store(false, Ordering::SeqCst);
            // Wait for a busy writer outside role_metadata_mu (role_delivery.go).
            if client.wmu.lock_timeout(ROLE_WRITE_CEILING).await.is_none() {
                self.request_resync(&client.id());
                return true;
            }
        }
        if client.session_revoked() || client.is_closed() {
            return false;
        }
        let Ok(env) = serde_json::from_slice::<EnvelopeHeader>(payload) else {
            return true;
        };
        let presence_type = if env.kind == ROLE_CHANNEL_DELIVERY {
            serde_json::from_str::<RoleChannelEnvelope>(env.data_str())
                .ok()
                .and_then(|w| serde_json::from_str::<EnvelopeHeader>(w.payload.get()).ok())
                .map(|inner| inner.kind)
                .unwrap_or("")
        } else {
            env.kind
        };
        let metadata = is_presence_signal(presence_type)
            || role_snapshot_event(env.kind)
            || matches!(
                env.kind,
                "speaking_changed"
                    | "whisper"
                    | "avatar_changed"
                    | EVENT_POKE
                    | "priority_speaker_changed"
                    | "screenshare_changed"
                    | "stream_watch_started"
                    | "stream_upload_changed"
                    | "position"
            );

        // A policy change delays the event; without the wait it would be lost.
        // A client whose queue fills up meanwhile is closed and reconnects.
        let Some(policy) = self.lease_when_available(client).await else {
            return false;
        };
        let meta = if metadata {
            Some(self.role_metadata_mu.lock().await)
        } else {
            None
        };
        if client.session_revoked() || client.is_closed() {
            return false;
        }
        let Some(frame) = self
            .role_broadcast_frame_async(client, payload, &policy.evaluator)
            .await
        else {
            return true;
        };
        // Whatever is decided from here on is written after this frame.
        let turn = client.wmu.queue();
        drop(meta);
        drop(policy);
        let ceiling = if metadata {
            METADATA_WRITE_CEILING
        } else {
            ROLE_WRITE_CEILING
        };
        let deadline = Instant::now() + ceiling;
        let Ok(_guard) = tokio::time::timeout(ceiling, turn).await else {
            if metadata && snapshot_recovers(&client.id(), payload) {
                self.request_resync(&client.id());
                return true;
            }
            self.close_overflowed_client(&client.id());
            return false;
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            if metadata && snapshot_recovers(&client.id(), payload) {
                self.request_resync(&client.id());
                return true;
            }
            self.close_overflowed_client(&client.id());
            return false;
        }
        client
            .write_frame_with_timeout(&frame, remaining)
            .await
            .is_ok()
    }

    /// Builds the snapshot `client` may see, with its own last channel move and
    /// presence grace (`roleSnapshotWithOwnMove` in `role_own_channel_move.go`).
    pub(crate) fn build_decorated_role_snapshot(
        &self,
        client: &Client,
        evaluator: &RoleEvaluator,
    ) -> TreeSnapshot {
        let mut snap = self.build_role_snapshot(evaluator, client.user_id(), &client.unique_id());
        self.own_moves
            .decorate_own_channel_move(self, &mut snap, client, evaluator);
        let (recipient_key, _) = client.presence_session_key();
        let uid = client.user_id();
        let show_stats = evaluator
            .evaluate(uid, 0, &Capability::VIEW_CONNECTION_INFO)
            .allowed;
        self.presence.decorate(
            &mut snap,
            |ch_id| {
                ch_id <= 0
                    || evaluator
                        .evaluate(uid, ch_id, &Capability::VIEW_CHANNEL)
                        .allowed
            },
            &recipient_key,
            show_stats,
            &client.unique_id(),
            system_time_to_go(SystemTime::now()),
        );
        snap
    }

    /// Always encodes a filtered, presence-decorated snapshot and records its digest
    /// without suppressing unchanged digests (`roleSnapshotFullFrame` in Go).
    fn role_snapshot_full_frame(
        &self,
        client: &Client,
        evaluator: &RoleEvaluator,
    ) -> Option<Frame> {
        let mut snap = self.build_decorated_role_snapshot(client, evaluator);
        let digest = snapshot_digest(&mut snap);
        let payload = serde_json::to_vec(&snap).ok()?;
        client.record_snapshot_digest(digest);
        Some(Frame::new(MSG_SNAPSHOT.raw(), payload))
    }

    /// Encodes a filtered, presence-decorated snapshot only when its digest differs
    /// from the last written snapshot (`roleSnapshotFrame` in Go, for `status_changed`).
    fn role_snapshot_dedup_frame(
        &self,
        client: &Client,
        evaluator: &RoleEvaluator,
    ) -> Option<Frame> {
        let mut snap = self.build_decorated_role_snapshot(client, evaluator);
        let digest = snapshot_digest(&mut snap);
        let payload = serde_json::to_vec(&snap).ok()?;
        if !client.record_snapshot_digest(digest) {
            return None;
        }
        Some(Frame::new(MSG_SNAPSHOT.raw(), payload))
    }

    fn presence_signal_visible(
        &self,
        viewer: &Client,
        evaluator: &RoleEvaluator,
        data: &[u8],
    ) -> bool {
        #[derive(Deserialize)]
        struct Signal<'a> {
            #[serde(default)]
            client_id: &'a str,
            #[serde(default)]
            from_unique_id: &'a str,
            #[serde(default)]
            unique_id: &'a str,
        }
        let Ok(sig) = serde_json::from_slice::<Signal>(data) else {
            return false;
        };
        if !sig.client_id.is_empty() {
            return self.role_poke_target_visible(evaluator, viewer, sig.client_id);
        }
        let uid = if !sig.from_unique_id.is_empty() {
            sig.from_unique_id
        } else {
            sig.unique_id
        };
        if uid.is_empty() {
            return false;
        }
        self.all_clients()
            .into_iter()
            .filter(|c| c.is_authed() && c.unique_id() == uid)
            .any(|c| self.role_poke_target_visible(evaluator, viewer, &c.id()))
    }

    /// Filters and transforms one queued broadcast event for `client` in role mode
    /// (`roleBroadcastFrame` in `role_delivery.go`). Default-denies unknown events.
    pub(crate) fn role_broadcast_frame(
        &self,
        client: &Client,
        payload: &[u8],
        evaluator: &RoleEvaluator,
    ) -> Option<Frame> {
        let env = serde_json::from_slice::<EnvelopeHeader>(payload).ok()?;
        let cid = client.id();
        if env.kind == ROLE_RESYNC_DELIVERY || structural_event(&cid, env.kind, env.data_bytes()) {
            return self.role_snapshot_full_frame(client, evaluator);
        }

        let mut out_payload: Option<Vec<u8>> = None;
        match env.kind {
            EVENT_STATUS_CHANGED => {
                return self.role_snapshot_dedup_frame(client, evaluator);
            }
            ROLE_CHANNEL_DELIVERY => {
                let wrapper = serde_json::from_str::<RoleChannelEnvelope>(env.data_str()).ok()?;
                if !evaluator
                    .evaluate(
                        client.user_id(),
                        wrapper.channel_id,
                        &Capability::VIEW_CHANNEL,
                    )
                    .allowed
                {
                    return None;
                }
                let inner_bytes = wrapper.payload.get().as_bytes();
                let inner = serde_json::from_slice::<EnvelopeHeader>(inner_bytes).ok()?;
                if inner.kind == "typing"
                    && !self.presence_signal_visible(client, evaluator, inner.data_bytes())
                {
                    return None;
                }
                if inner.kind == "discussion_changed"
                    && !evaluator
                        .evaluate(
                            client.user_id(),
                            wrapper.channel_id,
                            &Capability::READ_HISTORY,
                        )
                        .allowed
                {
                    return None;
                }
                if inner.kind == EVENT_CHAT {
                    let filtered =
                        recipient_chat_payload(inner.data_bytes(), &client.unique_id(), false)?;
                    out_payload = Some(filtered);
                } else {
                    out_payload = Some(inner_bytes.to_vec());
                }
            }
            EVENT_POKE => {
                #[derive(Deserialize)]
                struct PokeData<'a> {
                    #[serde(default)]
                    from_client_id: &'a str,
                }
                let ev = serde_json::from_str::<PokeData>(env.data_str()).ok()?;
                let sender = self.client_by_id(ev.from_client_id)?;
                if !sender.is_authed()
                    || !evaluator
                        .evaluate(sender.user_id(), 0, &Capability::POKE_MEMBERS)
                        .allowed
                    || !self.role_poke_target_visible(evaluator, &sender, &cid)
                {
                    return None;
                }
            }
            EVENT_STREAM_WATCH_RESUME => {
                if !self.stream_watch_resume_visible(client, evaluator, env.data_bytes()) {
                    return None;
                }
            }
            EVENT_ANNOUNCEMENT => {
                if !evaluator
                    .evaluate(client.user_id(), 0, &Capability::VIEW_CHANNEL)
                    .allowed
                {
                    return None;
                }
            }
            EVENT_KICKED => {
                // Only the kicked target reaches here; bystanders got a full snapshot above.
                #[derive(Deserialize)]
                struct KickCheck {
                    #[serde(default)]
                    client_id: String,
                }
                let kick = serde_json::from_str::<KickCheck>(env.data_str()).ok()?;
                if kick.client_id != cid {
                    return None;
                }
            }
            EVENT_CHAT => {
                // Channel/global messages must travel inside ROLE_CHANNEL_DELIVERY.
                // Only direct messages arrive unwrapped.
                let filtered = recipient_chat_payload(env.data_bytes(), &client.unique_id(), true)?;
                out_payload = Some(filtered);
            }
            "avatar_changed"
            | "speaking_changed"
            | "priority_speaker_changed"
            | "position"
            | "screenshare_changed" => {
                #[derive(Deserialize)]
                struct MemberSignal<'a> {
                    #[serde(default)]
                    client_id: &'a str,
                    #[serde(default)]
                    channel_id: Option<i64>,
                    #[serde(default)]
                    speaking: bool,
                    #[serde(default)]
                    active: bool,
                }
                let ev = serde_json::from_str::<MemberSignal>(env.data_str()).ok()?;
                let sm = self.deps.state.as_ref()?;
                let member = sm.get_client(ev.client_id)?;
                if !evaluator
                    .evaluate(
                        client.user_id(),
                        member.channel_id,
                        &Capability::VIEW_CHANNEL,
                    )
                    .allowed
                {
                    return None;
                }
                if env.kind == "speaking_changed"
                    && ev.speaking
                    && (member.server_muted || !member.is_speaking)
                {
                    return None;
                }
                if env.kind == "position" {
                    let recipient = sm.get_client(&cid)?;
                    if recipient.channel_id <= 0
                        || recipient.channel_id != member.channel_id
                        || !evaluator
                            .evaluate(
                                recipient.user_id,
                                recipient.channel_id,
                                &Capability::CONNECT,
                            )
                            .allowed
                    {
                        return None;
                    }
                }
                if (env.kind == "priority_speaker_changed" && ev.active != member.priority_speaker)
                    || (env.kind == "screenshare_changed" && ev.active != member.sharing)
                {
                    return None;
                }
                if ev.active
                    && ((env.kind == "priority_speaker_changed"
                        && (member.channel_id <= 0
                            || !evaluator
                                .evaluate(
                                    member.user_id,
                                    member.channel_id,
                                    &Capability::PRIORITY_SPEAKER,
                                )
                                .allowed))
                        || (env.kind == "screenshare_changed"
                            && (member.channel_id <= 0
                                || !evaluator
                                    .evaluate(
                                        member.user_id,
                                        member.channel_id,
                                        &Capability::SHARE_SCREEN,
                                    )
                                    .allowed)))
                {
                    return None;
                }
                if env.kind != "avatar_changed"
                    && ev.channel_id.is_none_or(|ch| ch != member.channel_id)
                {
                    return None;
                }
                if sm.presence_hidden(&member)
                    && member.unique_id != client.unique_id()
                    && !evaluator
                        .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed
                {
                    return None;
                }
            }
            "whisper" => {
                #[derive(Deserialize)]
                struct WhisperData<'a> {
                    #[serde(default)]
                    channel_id: i64,
                    #[serde(default)]
                    from_client_id: &'a str,
                    #[serde(default)]
                    speaking: bool,
                }
                let ev = serde_json::from_str::<WhisperData>(env.data_str()).ok()?;
                let sender = self.client_by_id(ev.from_client_id)?;
                if ev.channel_id <= 0 {
                    return None;
                }
                let sm = self.deps.state.as_ref()?;
                let source = sm.get_client(ev.from_client_id)?;
                if source.channel_id != ev.channel_id {
                    return None;
                }
                let target = sm.get_client(&cid)?;
                if target.channel_id <= 0
                    || !evaluator
                        .evaluate(client.user_id(), target.channel_id, &Capability::CONNECT)
                        .allowed
                    || !evaluator
                        .evaluate(
                            client.user_id(),
                            source.channel_id,
                            &Capability::VIEW_CHANNEL,
                        )
                        .allowed
                    || !evaluator
                        .evaluate(sender.user_id(), source.channel_id, &Capability::WHISPER)
                        .allowed
                    || !evaluator
                        .evaluate(sender.user_id(), target.channel_id, &Capability::WHISPER)
                        .allowed
                {
                    return None;
                }
                if ev.speaking
                    && (source.server_muted || target.server_deafened || !source.is_speaking)
                {
                    return None;
                }
                if sm.presence_hidden(&source)
                    && source.unique_id != client.unique_id()
                    && !evaluator
                        .evaluate(client.user_id(), 0, &Capability::VIEW_CONNECTION_INFO)
                        .allowed
                {
                    return None;
                }
            }
            "channel_icon_changed" => {
                #[derive(Deserialize)]
                struct ChannelEv {
                    #[serde(default)]
                    channel_id: i64,
                }
                let ev = serde_json::from_str::<ChannelEv>(env.data_str()).ok()?;
                if !evaluator
                    .evaluate(client.user_id(), ev.channel_id, &Capability::VIEW_CHANNEL)
                    .allowed
                {
                    return None;
                }
            }
            "conversation_typing" | "conversation_read" => {
                let deliverable = self
                    .deps
                    .extension_dispatcher
                    .as_ref()
                    .and_then(|ext| ext.allow_event(client, env.kind, env.data_bytes()))
                    .unwrap_or(false);
                if !deliverable
                    || !self.presence_signal_visible(client, evaluator, env.data_bytes())
                {
                    return None;
                }
            }
            "typing" | "dm_delivered" | "dm_read" => {
                if !self.presence_signal_visible(client, evaluator, env.data_bytes()) {
                    return None;
                }
            }
            "emoji_added"
            | "emoji_removed"
            | "emoji_renamed"
            | "server_banner_changed"
            | "olm_pending"
            | EVENT_SHUTDOWN_SCHEDULED
            | "server_shutdown"
            | "private_call"
            | "conversation_changed" => {}
            _ => {
                // Default-deny unknown event types in role mode.
                return None;
            }
        }
        Some(Frame::new(
            MSG_EVENT.raw(),
            out_payload.unwrap_or_else(|| payload.to_vec()),
        ))
    }

    /// Async wrapper around [`Self::role_broadcast_frame`] that also delegates
    /// extension-owned role events (such as `private_call_signal`,
    /// `stream_watch_started`, and `stream_upload_changed`) to
    /// `deps.extension_dispatcher`.
    async fn role_broadcast_frame_async(
        &self,
        client: &Client,
        payload: &[u8],
        evaluator: &RoleEvaluator,
    ) -> Option<Frame> {
        if let Some(frame) = self.role_broadcast_frame(client, payload, evaluator) {
            return Some(frame);
        }
        let ext = self.deps.extension_dispatcher.as_ref()?;
        let env = serde_json::from_slice::<EnvelopeHeader>(payload).ok()?;
        if ext
            .filter_role_event(self, client, env.kind, env.data_bytes(), evaluator)
            .await
            == Some(true)
        {
            return Some(Frame::new(MSG_EVENT.raw(), payload.to_vec()));
        }
        None
    }

    /// Writes a role-filtered broadcast payload directly to `client` (used for
    /// pending shutdown/announcement events right after login).
    pub async fn write_role_broadcast(
        &self,
        client: &Client,
        payload: &[u8],
    ) -> Result<(), DispatchError> {
        let frame = if self.deps.authority.is_some() {
            let evaluator = self
                .require_role_session(client)
                .map_err(|e| DispatchError::Protocol(e.to_string()))?;
            let Some(frame) = self
                .role_broadcast_frame_async(client, payload, &evaluator)
                .await
            else {
                return Ok(());
            };
            frame
        } else {
            Frame::new(MSG_EVENT.raw(), payload.to_vec())
        };
        client.queue_frame(frame, ROLE_WRITE_CEILING);
        Ok(())
    }

    /// Moves a seated encrypted-voice session with a channel move via the
    /// configured [`ExtensionDispatcher`], if any.
    pub fn carry_media_seat(
        &self,
        client_id: &str,
        channel_id: i64,
    ) -> Result<crate::media_e2ee::SeatUndo, noxa_netproto::MediaE2eeChannelFull> {
        if let Some(ext) = self.deps.extension_dispatcher.as_ref()
            && let Some(res) = ext.carry_media_seat(self, client_id, channel_id)
        {
            return res;
        }
        Ok(crate::media_e2ee::SeatUndo::noop())
    }

    /// Parks a session's encrypted-voice seat via the configured
    /// [`ExtensionDispatcher`], if any.
    pub fn park_media_seat(&self, client_id: &str) {
        if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
            ext.park_media_seat(client_id);
        }
    }

    /// Parks a session's encrypted-voice seat only while still seated in
    /// `channel_id` via the configured [`ExtensionDispatcher`], if any.
    pub fn park_media_seat_from(&self, client_id: &str, channel_id: i64) {
        if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
            ext.park_media_seat_from(client_id, channel_id);
        }
    }

    /// Releases a session's encrypted-voice seat via the configured
    /// [`ExtensionDispatcher`], if any.
    pub fn release_media_seat(&self, client_id: &str) {
        if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
            ext.release_media_seat(client_id);
        }
    }

    // --- Disconnect cleanup (tcp.go onDisconnect) ---

    /// Performs idempotent post-disconnect cleanup for `client`.
    pub async fn on_disconnect(self: &Arc<Self>, client: &Arc<Client>) {
        self.release_handover_slot(client);
        if let Some(handover_cid) = client.drop_handover() {
            self.resume.end_handover(&handover_cid, client);
        }
        let cid = client.id();
        client.detach_device_index(&self.device_sessions);
        self.media_seats.remove_client(&cid);
        self.own_moves.forget(&cid);
        if let Some(relay) = self.deps.relay.as_ref() {
            relay.remove(&cid);
        }
        if !client.needs_disconnect_cleanup() {
            // Core cleanup already ran (for example during moderation kick/ban)
            // or the session never authenticated. Still run extension teardown
            // once for authenticated sessions so extension-owned voice peers
            // and private-call participation do not leak, while preserving any
            // parked resume token.
            if client.claim_extension_disconnect_cleanup()
                && let Some(ext) = self.deps.extension_dispatcher.as_ref()
            {
                ext.on_disconnect(self, client).await;
            }
            return;
        }
        if self.deps.authority.is_some()
            && let Some(ft) = self.deps.file_transfer.as_ref()
        {
            ft.revoke_session_transfers(&cid);
        }

        let mut channel_id = 0i64;
        let mut was_invisible = false;
        let mut already_cleaned = false;
        let revoked = client.session_revoked();
        let mut departure = client.departure_reason().to_string();
        let mut kept = false;
        let mut removed_departure: Option<(
            noxa_state::Client,
            String,
            noxa_gocompat_time::Time,
            String,
            crate::session_resume::PreparedPark,
        )> = None;

        client.role_action_free().await;
        {
            let _meta = if self.deps.authority.is_some() {
                Some(self.role_metadata_mu.lock().await)
            } else {
                None
            };
            let _action = if self.deps.authority.is_some() {
                Some(client.lock_role_action().await)
            } else {
                None
            };
            if !client.needs_disconnect_cleanup() {
                already_cleaned = true;
            } else {
                if self.deps.authority.is_some() {
                    client.revoke_session();
                    self.unregister_client(client);
                }
                if let Some(sm) = self.deps.state.as_ref() {
                    let removed = if let Some(channels) = self.deps.channels.as_ref() {
                        match channels.remove_client(&cid).await {
                            Ok(removed) => removed,
                            Err(err) => {
                                tracing::warn!(
                                    client_id = %cid,
                                    error = %err,
                                    "channel backend remove_client failed; falling back to state removal"
                                );
                                sm.remove_client(&cid)
                            }
                        }
                    } else {
                        sm.remove_client(&cid)
                    };
                    if let Some(removed) = removed {
                        channel_id = removed.channel_id;
                        was_invisible = sm.presence_hidden(&removed);
                        let (key, _) = client.presence_session_key();
                        if !key.is_empty() {
                            let now = system_time_to_go(SystemTime::now());
                            let raw_dep = client.departure_reason().to_string();
                            // Snapshot parked state (including video_watch_pairs)
                            // BEFORE voice teardown, but do not publish the parked
                            // entry into `self.resume` until AFTER `ext.on_disconnect`
                            // finishes so a resumed session reusing `cid` can never
                            // race stale extension disconnect cleanup.
                            let prepared = self.prepare_park_session(client, &removed);
                            removed_departure = Some((removed, key, now, raw_dep, prepared));
                        }
                    }
                }
                self.release_media_seat(&cid);
                if let Some(voice) = self.deps.voice.as_ref()
                    && let Err(err) = voice.close_peer(&cid)
                {
                    tracing::warn!(client_id = %cid, error = %err, "voice session teardown failed");
                }
                client.mark_disconnect_cleaned();
            }
        }

        if already_cleaned {
            if client.claim_extension_disconnect_cleanup()
                && let Some(ext) = self.deps.extension_dispatcher.as_ref()
            {
                ext.on_disconnect(self, client).await;
            }
            return;
        }
        // Run extension disconnect cleanup strictly BEFORE publishing the
        // parked resume entry (and before `transport.rs` signals `mark_gone`)
        // so `claim_resume` can never reuse `cid` while stale cleanup is still
        // tearing down the old WebRTC peer, media seat, or private call.
        if client.claim_extension_disconnect_cleanup()
            && let Some(ext) = self.deps.extension_dispatcher.as_ref()
        {
            ext.on_disconnect(self, client).await;
        }

        if let Some((removed, key, now, raw_dep, prepared)) = removed_departure {
            let parked_reason = self.commit_park_session(client, prepared, &raw_dep, revoked, now);
            if !parked_reason.is_empty() {
                departure = parked_reason.to_string();
                kept = true;
            } else if raw_dep == DEPARTURE_UPDATING {
                departure.clear();
            } else {
                departure = raw_dep;
            }
            self.presence
                .note_departure(&cid, &key, &departure, channel_id, was_invisible, now);
            if (departure == DEPARTURE_UPDATING || departure == DEPARTURE_RECONNECTING)
                && !client.is_resume_takeover()
            {
                let mut ghost = updating_ghost(&removed);
                ghost.lost_aloud =
                    departure == DEPARTURE_RECONNECTING && client.is_fast_heartbeat();
                self.presence
                    .note_updating(&key, ghost, &departure, was_invisible, now);
                let srv_weak = Arc::downgrade(self);
                let key_owned = key.clone();
                let cid_owned = cid.clone();
                let uid_owned = client.unique_id();
                let nick_owned = client.nickname();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        tokio::time::sleep(PRESENCE_UPDATE_WINDOW).await;
                        if let Some(srv) = srv_weak.upgrade() {
                            srv.expire_updating_departure(
                                &key_owned,
                                &cid_owned,
                                &uid_owned,
                                &nick_owned,
                                now,
                            )
                            .await;
                        }
                    });
                }
            }
        }
        if !kept {
            self.resume.revoke(client);
        }

        if let Some(bc) = self.deps.broadcast.as_ref() {
            bc.unregister(&cid);
            if !(kept && client.is_resume_takeover()) {
                let ev = UserEvent {
                    client_id: cid.clone(),
                    unique_id: client.unique_id(),
                    nickname: client.nickname(),
                    reason: departure,
                    ..Default::default()
                };
                if was_invisible {
                    self.broadcast_to_admins(EVENT_USER_LEFT, &ev, &client.unique_id(), None);
                } else {
                    self.broadcast_user_event(EVENT_USER_LEFT, &ev);
                }
            }
        }

        if channel_id != 0 {
            self.rotate_scope_key(channel_id).await;
        }
    }

    /// Gracefully shuts down the control listener, notifies authenticated
    /// clients with a terminal `server_shutdown` event, closes every connection,
    /// drains active handlers up to `timeout`, closes the recorder, and drains
    /// shield transition audits (`Shutdown` in `tcp.go`).
    pub async fn shutdown(&self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        let already_stopping = {
            let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            let prev = lc.state >= LifecycleState::Stopping;
            if !prev {
                lc.state = LifecycleState::Stopping;
            }
            prev
        };

        // Stop accepting new connections immediately while flushing terminal events.
        let _ = self.stop_tx.send_replace(true);

        if !already_stopping {
            let clients = self.all_clients();
            let mut authed = Vec::new();
            for c in &clients {
                c.mark_close_cause(CONTROL_CLOSE_SHUTDOWN);
                if c.is_authed() {
                    authed.push(Arc::clone(c));
                }
            }
            // Send terminal server_shutdown events in parallel with bounded deadlines
            // BEFORE closing sockets or signalling conn_stop_tx to read loops.
            let mut handles = Vec::with_capacity(authed.len());
            for c in authed {
                handles.push(tokio::spawn(async move {
                    let nothing = serde_json::json!({});
                    crate::config_overview::write_terminal_event(&c, "server_shutdown", &nothing)
                        .await;
                }));
            }
            let flush_budget =
                Duration::from_millis(500).min(deadline.saturating_duration_since(Instant::now()));
            let _ = tokio::time::timeout(flush_budget, async {
                for h in handles {
                    let _ = h.await;
                }
            })
            .await;

            let _ = self.conn_stop_tx.send_replace(true);
            for c in clients {
                c.close_connection();
            }
        } else {
            let _ = self.conn_stop_tx.send_replace(true);
        }

        // Wait for all active connections to finish cleanup, bounded by remaining budget.
        let mut active_rx = self.active_conns_tx.subscribe();
        let drain_budget = deadline.saturating_duration_since(Instant::now());
        let drained_ok = tokio::time::timeout(drain_budget, active_rx.wait_for(|&n| n == 0))
            .await
            .is_ok();

        if let Some(rec) = self.deps.recorder.as_ref() {
            // Closing waits for ffmpeg to finish its files.
            let rec = Arc::clone(rec);
            let _ = tokio::task::spawn_blocking(move || rec.close()).await;
        }
        if let Some(ext) = self.deps.extension_dispatcher.as_ref() {
            ext.on_shutdown();
            let ext_budget = deadline.saturating_duration_since(Instant::now());
            ext.on_shutdown_drain(ext_budget).await;
        }
        let audit_budget = deadline.saturating_duration_since(Instant::now());
        self.drain_shield_audits(audit_budget).await;

        {
            let mut lc = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
            lc.state = LifecycleState::Stopped;
        }
        if !drained_ok {
            Err("context deadline exceeded".to_string())
        } else {
            Ok(())
        }
    }

    /// Convenience alias for `shutdown(configured_shutdown_timeout)` (`Server::close()`).
    pub async fn close(&self) -> Result<(), String> {
        let timeout = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            let nanos = cfg.shutdown_timeout.as_nanos();
            if nanos > 0 {
                Duration::from_nanos(nanos as u64)
            } else {
                Duration::from_secs(30)
            }
        };
        self.shutdown(timeout).await
    }
}

#[derive(Deserialize)]
struct EnvelopeHeader<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(default, borrow)]
    data: Option<&'a serde_json::value::RawValue>,
}

impl EnvelopeHeader<'_> {
    fn data_str(&self) -> &str {
        self.data.map_or("", serde_json::value::RawValue::get)
    }

    fn data_bytes(&self) -> &[u8] {
        self.data_str().as_bytes()
    }
}

#[derive(Deserialize)]
struct RoleChannelEnvelope<'a> {
    channel_id: i64,
    #[serde(borrow)]
    payload: &'a serde_json::value::RawValue,
}

fn snapshot_digest(snapshot: &mut TreeSnapshot) -> [u8; 32] {
    let saved = snapshot.generated_at.take();
    let bytes = serde_json::to_vec(snapshot).unwrap_or_default();
    snapshot.generated_at = saved;
    Sha256::digest(&bytes).into()
}

fn is_presence_signal(kind: &str) -> bool {
    matches!(
        kind,
        "typing" | "dm_delivered" | "dm_read" | "conversation_typing" | "conversation_read"
    )
}

fn role_snapshot_event(kind: &str) -> bool {
    structural_event_kind(kind)
        || matches!(
            kind,
            EVENT_STATUS_CHANGED | EVENT_KICKED | ROLE_RESYNC_DELIVERY
        )
}

fn recipient_chat_payload(data: &[u8], unique_id: &str, require_direct: bool) -> Option<Vec<u8>> {
    let mut obj =
        serde_json::from_slice::<serde_json::Map<String, serde_json::Value>>(data).ok()?;
    if require_direct
        && !obj
            .get("direct")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
    {
        return None;
    }
    for field in ["mentions", "role_mentions"] {
        if let Some(val) = obj.remove(field)
            && !unique_id.is_empty()
            && let Some(arr) = val.as_array()
            && arr.iter().any(|v| v.as_str() == Some(unique_id))
        {
            obj.insert(
                field.to_string(),
                serde_json::Value::Array(vec![serde_json::Value::String(unique_id.to_string())]),
            );
        }
    }
    event_envelope(EVENT_CHAT, &obj).ok()
}

fn structural_event(recipient_id: &str, kind: &str, data: &[u8]) -> bool {
    if structural_event_kind(kind) {
        return true;
    }
    if kind == EVENT_KICKED {
        #[derive(Deserialize)]
        struct KickTarget<'a> {
            #[serde(default)]
            client_id: &'a str,
        }
        return serde_json::from_slice::<KickTarget>(data)
            .is_ok_and(|k| k.client_id != recipient_id);
    }
    false
}

/// Reports whether a fresh snapshot recovers a missed broadcast delivery
/// (`snapshotRecovers` in `role_delivery.go`).
#[must_use]
pub fn snapshot_recovers(recipient_id: &str, payload: &[u8]) -> bool {
    let Ok(env) = serde_json::from_slice::<EnvelopeHeader>(payload) else {
        return false;
    };
    let kind = if env.kind == ROLE_CHANNEL_DELIVERY {
        #[derive(Deserialize)]
        struct Wrapper<'a> {
            #[serde(borrow)]
            payload: &'a serde_json::value::RawValue,
        }
        let Ok(w) = serde_json::from_str::<Wrapper>(env.data_str()) else {
            return false;
        };
        let Ok(inner) = serde_json::from_str::<EnvelopeHeader>(w.payload.get()) else {
            return false;
        };
        inner.kind
    } else {
        env.kind
    };
    match kind {
        "speaking_changed" | "typing" | "conversation_typing" => true,
        EVENT_KICKED => {
            #[derive(Deserialize)]
            struct KickTarget<'a> {
                #[serde(default)]
                client_id: &'a str,
            }
            serde_json::from_str::<KickTarget>(env.data_str())
                .is_ok_and(|k| k.client_id != recipient_id)
        }
        _ => role_snapshot_event(kind),
    }
}

fn structural_event_kind(kind: &str) -> bool {
    matches!(
        kind,
        EVENT_USER_JOINED
            | EVENT_USER_LEFT
            | EVENT_USER_MOVED
            | "media_device_changed"
            | EVENT_CHANNEL_CREATED
            | EVENT_CHANNEL_DELETED
            | EVENT_CHANNEL_UPDATED
            | EVENT_NICKNAME_CHANGED
            | "member_voice_changed"
            | "audio_state_changed"
            | "voice_queue_changed"
    )
}

/// Reports whether `payload` is a structural event replaced by a snapshot in role mode.
#[must_use]
pub fn structural_payload(recipient_id: &str, payload: &[u8]) -> bool {
    let Ok(env) = serde_json::from_slice::<EnvelopeHeader>(payload) else {
        return false;
    };
    structural_event(recipient_id, env.kind, env.data_bytes())
}
