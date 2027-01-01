//! Session binding, background drain lifecycle, product send/edit/delete
//! entries, and direct-message log projection (port of
//! `client/ratchet_session.go`).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_e2ee_durable::{self as durable, Handle, Namespace, Protection};
use noxa_e2ee_ratchet::Engine as RatchetEngine;
use noxa_netproto::{
    DM_ACTION_DELETE, DM_ACTION_EDIT, OlmAdmissionRequest, OlmDirectoryRequest, OlmDirectoryResult,
};
use noxa_olmdir::{Bundle, Reset, server_binding};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::e2ee::{
    DM_HISTORY_LOG_MAX, DmChange, DmEntry, DmLog, apply_dm_change_entry,
    apply_ratchet_disappearing_entry, reopen_redaction_for_late_edit,
};
use crate::identity::Identity;
use crate::identity_local_data::{DeletionFence, ratchet_store_key};
use crate::keyprotect::{KeyProtector, default_key_protector};

use super::consumer::{
    ControlHandlerFn, RATCHET_PROTOCOL, RatchetConsumer, RatchetCore, RatchetDeviceKeyProvider,
    RatchetError, RatchetIntent, RatchetOutcome, RatchetQuarantine, RatchetRecord, RatchetSigner,
    RatchetStore, RatchetTransportClient, RatchetTrustResetStore, ratchet_body_text,
    ratchet_detail, ratchet_json, ratchet_same_content, ratchet_semantic_key, rfail,
};
use super::control::{ControlDispatcher, RatchetControlIntent};
use super::recovery::recovery_failure_text;
use super::store::open_durable_ratchets;
use super::tombstone::{
    OwnedStoreLocks, RatchetLiveness, ratchet_store_dir, resolve_ratchet_tombstones,
};
use super::wire::{
    doorbell_drain_wait, new_client_msg_id, ratchet_body_disappearing, ratchet_chat_body_with,
    valid_disappear_ttl,
};

pub const ERR_RATCHET_UNAVAILABLE: &str =
    "secure messaging (noxa-olm-v1) is not ready for this session; nothing was sent";
pub const ERR_RATCHET_SERVER_OUTDATED: &str = "this server does not offer secure messaging (it needs an update, or it runs without control-channel TLS or its database); direct and group messages cannot be sent until it does";
pub const ERR_RATCHET_GUEST: &str = "this session has no identity key, so it cannot send direct or group messages; sign in with an identity";
pub const ERR_LEGACY_READ_ONLY: &str = "messages from before secure messaging was upgraded stay readable but can no longer be edited or deleted for others";
pub const ERR_RATCHET_IDENTITY_DELETED: &str =
    "secure messaging is unavailable: this identity's secure message store was deleted";

/// Maximum forward clock skew tolerated on a peer's disappearing timer change.
pub const DM_TIMER_SKEW_SECS: f64 = 300.0;

/// Process-wide stateless native Olm ratchet engine (`sharedRatchetEngine`).
pub fn shared_ratchet_engine() -> Arc<RatchetEngine> {
    static ENGINE: OnceLock<Arc<RatchetEngine>> = OnceLock::new();
    Arc::clone(ENGINE.get_or_init(|| Arc::new(RatchetEngine::new())))
}

/// Configuration for one connection manager's ratchet session (`ratchetConfig`).
#[derive(Clone, Default)]
pub struct RatchetConfig {
    /// Protected store base directory.
    pub dir: PathBuf,
    /// Server binding override when transport has no pinned TLS fingerprint
    /// (in-memory test transports).
    pub binding: String,
    /// Background drain period (`Duration::ZERO` defaults to 5s).
    pub poll: Duration,
    /// Optional local key protection override (tests).
    pub protection: Option<Protection>,
    /// Attempt TTL in seconds (`0` defaults to 300).
    pub attempt_ttl: i64,
}

/// Typed group send result (`ConversationSendResult`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ConversationSendResult {
    pub protocol: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub message_id: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub transport: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub logical_id: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<RatchetRecord>,
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Event payload emitted as `"ratchet_message"` (`RatchetMessageEvent`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RatchetMessageEvent {
    #[serde(flatten)]
    pub record: RatchetRecord,
    pub is_new: bool,
}

/// Text chat body (`ratchetTextBody`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RatchetTextBody {
    pub text: String,
    #[serde(rename = "sentAt")]
    pub sent_at: f64,
}

/// Builds a standard chat body JSON payload (`ratchetChatBody`).
#[must_use]
pub fn ratchet_chat_body(text: &str) -> Vec<u8> {
    let sent_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_millis() as f64) / 1000.0);
    ratchet_json(&RatchetTextBody {
        text: text.to_owned(),
        sent_at,
    })
}

/// Computes the `noxa-olm-v1` server binding from a verified TLS certificate
/// fingerprint or a test override (`ratchetBindingFor`).
pub fn ratchet_binding_for(fingerprint: &str, override_binding: &str) -> Result<String, String> {
    if !fingerprint.is_empty() {
        let cleaned = fingerprint.replace(':', "").to_ascii_lowercase();
        return server_binding(&cleaned).map_err(|e| e.to_string());
    }
    if override_binding.is_empty() {
        return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
    }
    Ok(override_binding.to_owned())
}

/// Reports whether an operation counts as sent (`ratchetSent`): an accepted
/// receipt is success even if post-commit housekeeping failed.
pub fn ratchet_sent(
    res: Result<RatchetOutcome, RatchetError>,
) -> Result<RatchetOutcome, RatchetError> {
    match res {
        Ok(out) => Ok(out),
        Err(err) => {
            if let Some(ref committed) = err.committed
                && let Some(ref receipt) = committed.receipt
                && receipt.state == "accepted"
            {
                return Ok((**committed).clone());
            }
            Err(err)
        }
    }
}

/// Maps a failed new-protocol send error to its user-facing text
/// (`ratchetFailure`).
#[must_use]
pub fn ratchet_failure(err: &RatchetError) -> String {
    warn!(detail = %ratchet_detail(err), "ratchet: send failed");
    if err.code() == "logical_mismatch" {
        return "a different message was already sent with this operation; nothing new was sent"
            .to_owned();
    }
    if let Some(ref committed) = err.committed
        && committed.receipt.is_none()
        && err.code() != "clock_skew"
    {
        return format!(
            "secure delivery is not confirmed yet ({}); the original message stays queued and is resolved exactly",
            err.code()
        );
    }
    match err.code() {
        "" => {
            let msg = err.to_string();
            if msg == ERR_RATCHET_SERVER_OUTDATED || msg == ERR_RATCHET_GUEST {
                msg
            } else {
                format!("secure send failed: {msg}")
            }
        }
        "device_unpublished" => {
            "secure send failed: device_unpublished — a device in this conversation has not set up secure messaging yet (it needs a current noXa app and to sign in once). Nothing was sent"
                .to_owned()
        }
        "exhausted" => {
            "secure send failed: exhausted — this device's secure message store is full. Nothing was sent"
                .to_owned()
        }
        "device_unavailable" => {
            "secure send failed: device_unavailable — that device is not available for secure messaging"
                .to_owned()
        }
        "untrusted_device" => {
            "secure send failed: untrusted_device — a device in this conversation is not confirmed. If this is a new computer, restore your identity backup here (Settings → Account); otherwise confirm the new device on one you already use (Settings → Devices). Nothing was sent"
                .to_owned()
        }
        "recovery_required" => {
            "secure send failed: recovery_required — this device has no keys for secure messages. Use Settings → Devices → Recover secure messaging. Nothing was sent"
                .to_owned()
        }
        code => format!("secure send failed: {code}"),
    }
}

/// Keeps pending new-protocol changes apart from legacy client message IDs in
/// shared pending-change maps (`ratchetPendingRef`).
#[must_use]
pub fn ratchet_pending_ref(reference: &str) -> String {
    format!("olm\x00{reference}")
}

/// Default Ed25519 signer backed by a loaded 64-byte private key
/// (`noxa_auth::load_private_key`).
pub struct IdentityRatchetSigner {
    signing_key: Zeroizing<[u8; 64]>,
    own_pub: [u8; 32],
    assert_current: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
}

impl IdentityRatchetSigner {
    pub fn from_pem(
        private_key_pem: &str,
        assert_current: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    ) -> Result<Self, String> {
        let signing_key =
            noxa_auth::load_private_key(private_key_pem).map_err(|e| e.to_string())?;
        let mut own_pub = [0u8; 32];
        own_pub.copy_from_slice(&signing_key[32..64]);
        Ok(Self {
            signing_key,
            own_pub,
            assert_current,
        })
    }
}

impl RatchetSigner for IdentityRatchetSigner {
    fn sign_bundle(&self, bundle: Bundle) -> Result<Bundle, RatchetError> {
        if let Err(reason) = (self.assert_current)() {
            return Err(RatchetError::wrapped("fenced", reason));
        }
        bundle
            .sign(&self.signing_key[..])
            .map_err(|e| RatchetError::wrapped("invalid", e.to_string()))
    }

    fn sign_reset(&self, reset: Reset) -> Result<Reset, RatchetError> {
        if let Err(reason) = (self.assert_current)() {
            return Err(RatchetError::wrapped("fenced", reason));
        }
        reset
            .sign(&self.signing_key[..])
            .map_err(|e| RatchetError::wrapped("invalid", e.to_string()))
    }

    fn own_key(&self) -> Option<[u8; 32]> {
        Some(self.own_pub)
    }
}

/// Narrow host abstraction connecting [`RatchetSessionManager`] to a live
/// connection / UI / device directory (Waves 7C-2 and 7D).
pub trait RatchetSessionHost: Send + Sync {
    fn admission_request(
        &self,
        conn_id: u64,
        req: OlmAdmissionRequest,
    ) -> Result<Vec<u8>, RatchetError>;
    fn directory_request(
        &self,
        conn_id: u64,
        req: OlmDirectoryRequest,
    ) -> Result<OlmDirectoryResult, RatchetError>;
    fn device_key(
        &self,
        conn_id: u64,
        principal: &str,
        device: &str,
        fresh: bool,
    ) -> Result<[u8; 32], RatchetError>;
    fn trust_reset_store(&self) -> Option<Arc<dyn RatchetTrustResetStore>> {
        None
    }
    /// Records of the archive of `_server`, before anything shows them.
    /// Takes records of the archive. `is_new`: this device has not had it
    /// before. `replay`: the whole archive is read again at the start, and
    /// nothing was sent or received now.
    fn on_project(&self, _server: &str, _records: &[RatchetRecord], _is_new: bool, _replay: bool) {}
    fn on_emit_event(&self, _event_json: &str) {}
    fn on_sync_own_revocations(&self, _consumer: &RatchetConsumer) {}
    fn core_override(&self, _ns: &Namespace) -> Option<Arc<dyn RatchetCore>> {
        None
    }
    fn key_protector(&self) -> Arc<dyn KeyProtector> {
        default_key_protector()
    }
}

struct HostTransport {
    conn_id: u64,
    host: Arc<dyn RatchetSessionHost>,
}

impl RatchetTransportClient for HostTransport {
    fn admission(&self, req: OlmAdmissionRequest) -> Result<Vec<u8>, RatchetError> {
        self.host.admission_request(self.conn_id, req)
    }

    fn directory(&self, req: OlmDirectoryRequest) -> Result<OlmDirectoryResult, RatchetError> {
        self.host.directory_request(self.conn_id, req)
    }
}

struct HostDeviceKeys {
    conn_id: u64,
    host: Arc<dyn RatchetSessionHost>,
}

impl RatchetDeviceKeyProvider for HostDeviceKeys {
    fn device_key(
        &self,
        principal: &str,
        device: &str,
        fresh: bool,
    ) -> Result<[u8; 32], RatchetError> {
        self.host.device_key(self.conn_id, principal, device, fresh)
    }
}

struct DrainSignal {
    mu: Mutex<DrainSignalState>,
    cv: Condvar,
}

#[derive(Default)]
struct DrainSignalState {
    quit: bool,
    woken: bool,
}

impl DrainSignal {
    fn new() -> Self {
        Self {
            mu: Mutex::new(DrainSignalState::default()),
            cv: Condvar::new(),
        }
    }

    fn wake(&self) {
        let mut st = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.woken = true;
        self.cv.notify_all();
    }

    fn quit(&self) {
        let mut st = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        st.quit = true;
        self.cv.notify_all();
    }

    /// Waits up to `poll` for either a wake doorbell or quit.
    /// Returns `(should_quit, was_woken)`.
    fn wait_next(&self, poll: Duration) -> (bool, bool) {
        let mut st = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        if st.quit {
            return (true, false);
        }
        if st.woken {
            st.woken = false;
            return (false, true);
        }
        let (mut guard, _) = self
            .cv
            .wait_timeout_while(st, poll, |s| !s.quit && !s.woken)
            .unwrap_or_else(PoisonError::into_inner);
        if guard.quit {
            return (true, false);
        }
        let woken = guard.woken;
        guard.woken = false;
        (false, woken)
    }

    /// Sleeps up to `dur`, returning `true` if quit was requested.
    fn wait_quit(&self, dur: Duration) -> bool {
        let st = self.mu.lock().unwrap_or_else(PoisonError::into_inner);
        if st.quit {
            return true;
        }
        let (guard, _) = self
            .cv
            .wait_timeout_while(st, dur, |s| !s.quit)
            .unwrap_or_else(PoisonError::into_inner);
        guard.quit
    }
}

/// Active consumer session bound to one `(conn_id, epoch)` (`ratchetSession`).
pub struct RatchetSession {
    pub conn_id: u64,
    pub epoch: u64,
    handle: Arc<Handle>,
    consumer: Arc<RatchetConsumer>,
    signal: Arc<DrainSignal>,
    drain_thread: Mutex<Option<JoinHandle<()>>>,
    stopped: AtomicBool,
}

impl RatchetSession {
    #[must_use]
    pub fn consumer(&self) -> Arc<RatchetConsumer> {
        Arc::clone(&self.consumer)
    }

    /// Idempotently cancels the consumer, joins the background drain thread,
    /// and closes the shared durable store handle.
    pub fn stop(&self) {
        if self.stopped.swap(true, Ordering::SeqCst) {
            return;
        }
        self.signal.quit();
        self.consumer.close();
        if let Some(handle) = self
            .drain_thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
        let _ = self.handle.close();
    }
}

impl Drop for RatchetSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Connection parameters attached to a [`RatchetSessionManager`].
#[derive(Clone)]
pub struct RatchetConnectionContext {
    pub conn_id: u64,
    pub epoch: u64,
    pub identity: Option<Identity>,
    pub unique_id: String,
    pub device_id: String,
    pub fingerprint: String,
    pub keyless: bool,
    pub supports_olm: bool,
}

struct SessionManagerState {
    conn: Option<RatchetConnectionContext>,
    closed: bool,
    ratchet_default: bool,
    ratchet_cfg: Option<RatchetConfig>,
    ratchet_sess: Option<Arc<RatchetSession>>,
    ratchet_starting_conn: Option<u64>,
    ratchet_start_at: Option<Instant>,
    ratchet_start_err: Option<String>,
    ratchet_edits: HashMap<String, String>,
}

/// Coordinates a connection manager's `RatchetSession`, control dispatcher,
/// edit ID tracking, and start gating (`connManager` ratchet fields).
pub struct RatchetSessionManager {
    state: Arc<Mutex<SessionManagerState>>,
    host: Arc<dyn RatchetSessionHost>,
    fence: Arc<DeletionFence>,
    locks: Arc<OwnedStoreLocks>,
    controls: Arc<ControlDispatcher>,
}

impl RatchetSessionManager {
    #[must_use]
    pub fn new(
        host: Arc<dyn RatchetSessionHost>,
        fence: Arc<DeletionFence>,
        locks: Arc<OwnedStoreLocks>,
        ratchet_default: bool,
        ratchet_cfg: Option<RatchetConfig>,
    ) -> Self {
        Self {
            state: Arc::new(Mutex::new(SessionManagerState {
                conn: None,
                closed: false,
                ratchet_default,
                ratchet_cfg,
                ratchet_sess: None,
                ratchet_starting_conn: None,
                ratchet_start_at: None,
                ratchet_start_err: None,
                ratchet_edits: HashMap::new(),
            })),
            host,
            fence,
            locks,
            controls: Arc::new(ControlDispatcher::new()),
        }
    }

    /// Attaches a new authenticated connection context.
    pub fn attach_connection(&self, ctx: RatchetConnectionContext) {
        let old = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.conn = Some(ctx);
            st.ratchet_start_err = None;
            st.ratchet_edits.clear();
            st.ratchet_sess.take()
        };
        if let Some(sess) = old {
            sess.stop();
        }
        self.controls.attach();
    }

    /// Detaches the current connection, stopping any live session and clearing
    /// stale start failures and queued controls.
    pub fn detach(&self) {
        let old = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.conn = None;
            st.ratchet_start_err = None;
            st.ratchet_edits.clear();
            st.ratchet_sess.take()
        };
        self.controls.detach();
        if let Some(sess) = old {
            sess.stop();
        }
    }

    /// Permanently closes the manager and stops any live session.
    pub fn close(&self) {
        let old = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            st.closed = true;
            st.conn = None;
            st.ratchet_sess.take()
        };
        self.controls.close();
        if let Some(sess) = old {
            sess.stop();
        }
    }

    /// Stops and detaches the active session only if it belongs to `public_key`
    /// (used during identity deletion). Returns `true` if a session was stopped.
    pub fn stop_session_for_identity(&self, public_key: &str) -> bool {
        let old = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let matches = st
                .conn
                .as_ref()
                .and_then(|c| c.identity.as_ref())
                .is_some_and(|id| id.public_key == public_key);
            if matches {
                st.ratchet_sess.take()
            } else {
                None
            }
        };
        if let Some(sess) = old {
            sess.stop();
            true
        } else {
            false
        }
    }

    /// Registers a handler for delivered controls (survives reconnects).
    pub fn on_ratchet_control(&self, handler: ControlHandlerFn) {
        self.controls.on_control(handler);
    }

    /// Wakes the background drain loop (`ringRatchet`).
    pub fn ring_ratchet(&self) {
        let sess = self
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ratchet_sess
            .clone();
        if let Some(s) = sess {
            s.signal.wake();
        }
    }

    /// Reports whether this manager is configured for `noxa-olm-v1`.
    #[must_use]
    pub fn ratchet_configured(&self) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.ratchet_cfg.is_some() || st.ratchet_default
    }

    /// Returns the active consumer bound to `conn_id` (or current connection
    /// when `None`).
    pub fn ratchet_consumer_on(
        &self,
        conn_id: Option<u64>,
    ) -> Result<Arc<RatchetConsumer>, RatchetError> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref sess) = st.ratchet_sess else {
            return Err(RatchetError::uncoded(ERR_RATCHET_UNAVAILABLE));
        };
        let Some(ref conn) = st.conn else {
            return Err(RatchetError::uncoded(ERR_RATCHET_UNAVAILABLE));
        };
        if sess.conn_id != conn.conn_id
            || sess.epoch != conn.epoch
            || conn_id.is_some_and(|want| want != sess.conn_id)
        {
            return Err(RatchetError::uncoded(ERR_RATCHET_UNAVAILABLE));
        }
        Ok(sess.consumer())
    }

    /// Same as [`Self::ratchet_consumer_on`] for send paths: surfaces any
    /// recorded start failure for the current connection.
    pub fn ratchet_send_consumer(
        &self,
        conn_id: Option<u64>,
    ) -> Result<Arc<RatchetConsumer>, RatchetError> {
        if let Ok(c) = self.ratchet_consumer_on(conn_id) {
            return Ok(c);
        }
        let (start_err, own) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let own =
                conn_id.is_none() || st.conn.as_ref().is_some_and(|c| Some(c.conn_id) == conn_id);
            (st.ratchet_start_err.clone(), own)
        };
        if let Some(err_msg) = start_err
            && own
        {
            return Err(RatchetError::uncoded(err_msg));
        }
        Err(RatchetError::uncoded(ERR_RATCHET_UNAVAILABLE))
    }

    /// Returns the waiting entries' blocked reason while a session cannot
    /// attach (`ratchetBlockedReason`).
    #[must_use]
    pub fn ratchet_blocked_reason(&self) -> (String, bool) {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(ref err) = st.ratchet_start_err else {
            return (String::new(), false);
        };
        let should_retry = st.conn.is_some()
            && st.ratchet_starting_conn.is_none()
            && st
                .ratchet_start_at
                .is_some_and(|t| t.elapsed() > Duration::from_secs(30));
        (format!("secure messaging unavailable: {err}"), should_retry)
    }

    /// Computes this connection's `noxa-olm-v1` server binding.
    pub fn ratchet_server_binding(&self) -> Result<String, String> {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let fp = st
            .conn
            .as_ref()
            .map(|c| c.fingerprint.as_str())
            .unwrap_or("");
        let ov = st
            .ratchet_cfg
            .as_ref()
            .map(|c| c.binding.as_str())
            .unwrap_or("");
        ratchet_binding_for(fp, ov)
    }

    /// Whether the session of this connection is being started right now.
    #[must_use]
    pub fn is_starting(&self, conn_id: u64) -> bool {
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.ratchet_starting_conn == Some(conn_id)
    }

    /// Single-flight per-connection session start (`startRatchetRecorded`).
    pub fn start_ratchet_recorded(&self, conn_id: u64) -> Result<(), String> {
        {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            if st.ratchet_starting_conn == Some(conn_id)
                || st.conn.as_ref().is_none_or(|c| c.conn_id != conn_id)
            {
                return Ok(());
            }
            st.ratchet_starting_conn = Some(conn_id);
            st.ratchet_start_at = Some(Instant::now());
        }
        struct StartingGuard<'a> {
            state: &'a Mutex<SessionManagerState>,
            conn_id: u64,
            cleared: bool,
        }
        impl Drop for StartingGuard<'_> {
            fn drop(&mut self) {
                if !self.cleared {
                    let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                    if st.ratchet_starting_conn == Some(self.conn_id) {
                        st.ratchet_starting_conn = None;
                    }
                }
            }
        }
        let mut guard = StartingGuard {
            state: &self.state,
            conn_id,
            cleared: false,
        };
        let res = self.start_ratchet(conn_id);
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if st.ratchet_starting_conn == Some(conn_id) {
            st.ratchet_starting_conn = None;
        }
        guard.cleared = true;
        if st.conn.as_ref().is_some_and(|c| c.conn_id == conn_id) {
            st.ratchet_start_err = res.as_ref().err().cloned();
        }
        res
    }

    /// Opens the shared protected store for the authenticated namespace,
    /// attaches projections and control handlers, replays the archive, and
    /// starts the session-owned background drain thread (`startRatchet`).
    pub fn start_ratchet(&self, conn_id: u64) -> Result<(), String> {
        let (cfg_opt, enabled, conn_opt, closed) = {
            let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                st.ratchet_cfg.clone(),
                st.ratchet_default,
                st.conn.clone(),
                st.closed,
            )
        };
        let Some(conn) = conn_opt else {
            return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
        };
        if conn.conn_id != conn_id || closed {
            return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
        }
        let cfg = match cfg_opt {
            Some(c) => c,
            None => {
                if !enabled {
                    return Ok(());
                }
                if conn.keyless {
                    return Err(ERR_RATCHET_GUEST.to_owned());
                }
                if !conn.supports_olm {
                    return Err(ERR_RATCHET_SERVER_OUTDATED.to_owned());
                }
                RatchetConfig::default()
            }
        };
        let Some(identity) = conn.identity else {
            return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
        };
        if conn.unique_id.is_empty() || conn.device_id.is_empty() {
            return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
        }
        let _id_guard = self.locks.lock_identity(&identity.public_key);
        if self.fence.is_deleted(&identity.public_key) {
            return Err(ERR_RATCHET_IDENTITY_DELETED.to_owned());
        }
        let base = if cfg.dir.as_os_str().is_empty() {
            crate::fs_util::user_config_dir()
                .map_err(|e| e.to_string())?
                .join("noxa")
                .join("ratchet")
        } else {
            cfg.dir.clone()
        };
        let store_dir = ratchet_store_dir(&base, &identity.public_key);
        resolve_ratchet_tombstones(
            &base,
            &ratchet_store_key(&identity.public_key),
            RatchetLiveness::Yes,
        )
        .map_err(|e| {
            format!("secure message store: an interrupted deletion could not be restored yet: {e}")
        })?;
        let binding = ratchet_binding_for(&conn.fingerprint, &cfg.binding)?;
        let ns = Namespace::new(binding, conn.unique_id.clone(), conn.device_id.clone());
        let handle = if let Some(prot) = cfg.protection.clone() {
            durable::open_shared(&store_dir, ns.clone(), prot)
        } else {
            let (_, secret) = identity.x25519()?;
            let secret = Zeroizing::new(secret);
            open_durable_ratchets(
                &store_dir,
                ns.clone(),
                &secret[..],
                self.host.key_protector(),
            )
        }
        .map_err(|e| format!("secure message store: {e}"))?;
        let handle = Arc::new(handle);

        let state_ref = Arc::downgrade(&self.state);
        let pub_key = identity.public_key.clone();
        let epoch = conn.epoch;
        let assert_current: Arc<dyn Fn() -> Result<(), String> + Send + Sync> =
            Arc::new(move || {
                let Some(state_arc) = state_ref.upgrade() else {
                    return Err("session replaced".to_owned());
                };
                let st = state_arc.lock().unwrap_or_else(PoisonError::into_inner);
                let ok = !st.closed
                    && st.conn.as_ref().is_some_and(|c| {
                        c.conn_id == conn_id
                            && c.epoch == epoch
                            && c.identity
                                .as_ref()
                                .is_some_and(|id| id.public_key == pub_key)
                    });
                if ok {
                    Ok(())
                } else {
                    Err("session replaced".to_owned())
                }
            });

        let signer = match IdentityRatchetSigner::from_pem(
            &identity.private_key,
            Arc::clone(&assert_current),
        ) {
            Ok(s) => Arc::new(s),
            Err(err) => {
                let _ = handle.close();
                return Err(err);
            }
        };

        let core: Arc<dyn RatchetCore> = self
            .host
            .core_override(&ns)
            .unwrap_or_else(|| shared_ratchet_engine());

        let host_for_full = Arc::clone(&self.host);
        let store_full = Arc::new(move || {
            host_for_full.on_emit_event(r#"{"type":"ratchet_store_full","data":{}}"#);
        });

        let consumer = match RatchetConsumer::new(super::consumer::RatchetDeps {
            store: RatchetStore::Shared(Arc::clone(&handle)),
            core,
            namespace: ns,
            transport: Arc::new(HostTransport {
                conn_id,
                host: Arc::clone(&self.host),
            }),
            device_keys: Arc::new(HostDeviceKeys {
                conn_id,
                host: Arc::clone(&self.host),
            }),
            signer,
            assert_current: Arc::clone(&assert_current),
            trust_reset: self.host.trust_reset_store(),
            store_full: Some(store_full),
            attempt_ttl: cfg.attempt_ttl,
            refresh_every: Duration::ZERO,
            now: None,
            before_commit: None,
        }) {
            Ok(c) => Arc::new(c),
            Err(err) => {
                let _ = handle.close();
                return Err(err.to_string());
            }
        };

        let host_proj = Arc::clone(&self.host);
        let cur_proj = Arc::clone(&assert_current);
        let archive = consumer.namespace().server.clone();
        consumer.project(Arc::new(move |rec, is_new| {
            if rec.protocol != RATCHET_PROTOCOL {
                return;
            }
            host_proj.on_project(&archive, std::slice::from_ref(&rec), is_new, false);
            if cur_proj().is_err() {
                return;
            }
            let ev = RatchetMessageEvent {
                record: rec,
                is_new,
            };
            if let Ok(data) = serde_json::to_value(&ev) {
                let env = serde_json::json!({ "type": "ratchet_message", "data": data });
                if let Ok(s) = serde_json::to_string(&env) {
                    host_proj.on_emit_event(&s);
                }
            }
        }));

        let ctl_disp = Arc::clone(&self.controls);
        consumer.on_control(Arc::new(move |ctl| {
            ctl_disp.dispatch(ctl);
        }));

        let signal = Arc::new(DrainSignal::new());
        let poll = if cfg.poll.is_zero() {
            Duration::from_secs(5)
        } else {
            cfg.poll
        };

        // Sync own revocations before publishing the session or starting the
        // drain loop so revoked devices are recorded before any delivery is
        // processed or outbound send uses this consumer.
        self.host.on_sync_own_revocations(&consumer);

        let old = {
            let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let still_valid = !st.closed
                && !self.fence.is_deleted(&identity.public_key)
                && st
                    .conn
                    .as_ref()
                    .is_some_and(|c| c.conn_id == conn_id && c.epoch == epoch);
            if !still_valid {
                drop(st);
                consumer.close();
                let _ = handle.close();
                return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
            }
            let drain_consumer = Arc::clone(&consumer);
            let drain_signal = Arc::clone(&signal);
            let drain_host = Arc::clone(&self.host);
            let join = match thread::Builder::new()
                .name("ratchet-drain".to_owned())
                .spawn(move || {
                    run_drain_loop(drain_consumer, drain_signal, drain_host, poll);
                }) {
                Ok(j) => j,
                Err(err) => {
                    drop(st);
                    consumer.close();
                    let _ = handle.close();
                    return Err(format!("ratchet drain thread: {err}"));
                }
            };
            let sess = Arc::new(RatchetSession {
                conn_id,
                epoch,
                handle,
                consumer: Arc::clone(&consumer),
                signal,
                drain_thread: Mutex::new(Some(join)),
                stopped: AtomicBool::new(false),
            });
            st.ratchet_start_err = None;
            st.ratchet_sess.replace(sess)
        };

        if let Some(old_sess) = old {
            let _ = thread::Builder::new()
                .name("ratchet-stop-old".to_owned())
                .spawn(move || old_sess.stop());
        }
        Ok(())
    }

    /// Sends one direct text message (with optional disappearing TTL).
    pub fn send_ratchet_direct(
        &self,
        conn_id: Option<u64>,
        logical_id: &str,
        peer: &str,
        text: &str,
        ttl: i64,
    ) -> Result<RatchetOutcome, RatchetError> {
        let c = self.ratchet_send_consumer(conn_id)?;
        let ttl = if valid_disappear_ttl(ttl) { ttl } else { 0 };
        let sent_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0, |d| (d.as_millis() as f64) / 1000.0);
        let intent = RatchetIntent {
            logical_id: logical_id.to_owned(),
            scope: "direct".to_owned(),
            peer: peer.to_owned(),
            device: String::new(),
            conversation: String::new(),
            purpose: "chat".to_owned(),
            reference: String::new(),
            body: ratchet_chat_body_with(text, sent_at, ttl, None),
        };
        let sent = ratchet_sent(c.send(intent.clone()))?;
        if sent.reused && !ratchet_same_content(&sent.record, &intent) {
            return Err(super::consumer::with_committed(
                rfail("logical_mismatch"),
                sent,
            ));
        }
        Ok(sent)
    }

    /// Sends one private group message (`sendRatchetGroup`).
    pub fn send_ratchet_group(
        &self,
        group_id: &str,
        reference: &str,
        text: &str,
    ) -> Result<ConversationSendResult, String> {
        let c = self
            .ratchet_send_consumer(None)
            .map_err(|e| ratchet_failure(&e))?;
        let intent = RatchetIntent {
            logical_id: reference.to_owned(),
            scope: "group".to_owned(),
            peer: String::new(),
            device: String::new(),
            conversation: group_id.to_owned(),
            purpose: "chat".to_owned(),
            reference: String::new(),
            body: ratchet_chat_body(text),
        };
        let out = ratchet_sent(c.send(intent.clone())).map_err(|e| ratchet_failure(&e))?;
        if out.reused && !ratchet_same_content(&out.record, &intent) {
            return Err(ratchet_failure(&super::consumer::with_committed(
                rfail("logical_mismatch"),
                out,
            )));
        }
        let receipt = out.receipt.unwrap_or_default();
        Ok(ConversationSendResult {
            protocol: RATCHET_PROTOCOL.to_owned(),
            message_id: 0,
            transport: receipt.message_id,
            key: out.record.key.clone(),
            logical_id: out.record.logical_id.clone(),
            status: receipt.state,
            reused: out.reused,
            record: Some(out.record),
        })
    }

    /// Sends an authenticated edit or delete of one of this account's
    /// direct messages (`changeRatchetDirect`).
    pub fn change_ratchet_direct(
        &self,
        peer: &str,
        reference: &str,
        action: &str,
        text: &str,
    ) -> Result<(), String> {
        let c = self
            .ratchet_send_consumer(None)
            .map_err(|e| ratchet_failure(&e))?;
        let body = if action == DM_ACTION_EDIT {
            #[derive(Serialize)]
            struct EditBody<'a> {
                text: &'a str,
            }
            ratchet_json(&EditBody { text })
        } else {
            b"{}".to_vec()
        };
        let mut id = format!("delete:{reference}");
        let mut key = String::new();
        if action == DM_ACTION_EDIT {
            key = format!("{peer}\x00{reference}\x00{text}");
            id = {
                let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
                st.ratchet_edits
                    .entry(key.clone())
                    .or_insert_with(|| format!("edit:{}", new_client_msg_id()))
                    .clone()
            };
            if let Ok(state) = c.logical_state(&id)
                && state == "accepted"
            {
                id = format!("edit:{}", new_client_msg_id());
                self.state
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .ratchet_edits
                    .insert(key.clone(), id.clone());
            }
        }
        let res = ratchet_sent(c.send(RatchetIntent {
            logical_id: id,
            scope: "direct".to_owned(),
            peer: peer.to_owned(),
            device: String::new(),
            conversation: String::new(),
            purpose: action.to_owned(),
            reference: reference.to_owned(),
            body,
        }));
        match res {
            Ok(_) => {
                if !key.is_empty() {
                    self.state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .ratchet_edits
                        .remove(&key);
                }
                Ok(())
            }
            Err(err) => {
                if !key.is_empty() && err.committed.as_ref().is_none_or(|c| c.receipt.is_some()) {
                    self.state
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .ratchet_edits
                        .remove(&key);
                }
                Err(ratchet_failure(&err))
            }
        }
    }

    /// Sends one explicitly targeted media control (`SendRatchetControl`).
    pub fn send_ratchet_control(
        &self,
        intent: RatchetControlIntent,
    ) -> Result<RatchetOutcome, RatchetError> {
        let c = self.ratchet_send_consumer(None)?;
        c.send_control(intent)
    }

    /// Returns authoritative `noxa-olm-v1` group conversation records, oldest
    /// first (`ratchetConversationHistory`).
    pub fn ratchet_conversation_history(
        &self,
        group_id: &str,
    ) -> Result<Vec<RatchetRecord>, RatchetError> {
        if !self.ratchet_configured() {
            return Ok(Vec::new());
        }
        let c = self.ratchet_consumer_on(None)?;
        let records = c.history()?;
        Ok(records
            .into_iter()
            .filter(|r| r.scope == "group" && r.conversation == group_id)
            .collect())
    }

    /// Applies a confirmed trust reset immediately when a session is live.
    pub fn apply_ratchet_trust_reset(&self, uid: &str) {
        let Ok(c) = self.ratchet_consumer_on(None) else {
            return;
        };
        let Some(store) = self.host.trust_reset_store() else {
            return;
        };
        let Ok(Some(token)) = store.trust_reset(uid) else {
            return;
        };
        if token.is_empty() {
            return;
        }
        if let Err(err) = c.reset_trust(uid) {
            warn!(contact = %uid, error = %err, "ratchet: trust reset stays pending");
            let ev = serde_json::json!({
                "type": "ratchet_trust",
                "data": { "contact": uid, "state": "pending", "error": err.code() }
            });
            if let Ok(s) = serde_json::to_string(&ev) {
                self.host.on_emit_event(&s);
            }
        }
    }

    /// Explicit user-initiated recovery (`RecoverSecureMessagingForTab`).
    pub fn recover_secure_messaging(&self) -> Result<(), String> {
        let c = self
            .ratchet_consumer_on(None)
            .map_err(|_| "secure messaging is not active on this connection".to_owned())?;
        c.recover_account("restored")
            .map_err(|e| recovery_failure_text(&e))
    }

    /// Explicit cancellation of a pending recovery (`CancelSecureMessagingRecoveryForTab`).
    pub fn cancel_secure_messaging_recovery(&self) -> Result<String, String> {
        let c = self
            .ratchet_consumer_on(None)
            .map_err(|_| "secure messaging is not active on this connection".to_owned())?;
        c.cancel_recovery().map_err(|e| recovery_failure_text(&e))
    }
}

fn run_drain_loop(
    consumer: Arc<RatchetConsumer>,
    signal: Arc<DrainSignal>,
    host: Arc<dyn RatchetSessionHost>,
    poll: Duration,
) {
    consumer.forget_retired_controls();
    match consumer.history() {
        Ok(records) => {
            if consumer.check().is_err() {
                return;
            }
            let current: Vec<RatchetRecord> = records
                .into_iter()
                .filter(|r| r.protocol == RATCHET_PROTOCOL)
                .collect();
            host.on_project(&consumer.namespace().server, &current, false, true);
        }
        Err(err) => {
            warn!(error = %err, "ratchet: history replay failed");
        }
    }

    let mut last_quarantine = String::new();
    let mut last_err = String::new();
    let mut rung = false;
    loop {
        let drained_at = Instant::now();
        match consumer.poll(rung) {
            Ok(list) => {
                last_err.clear();
                let key = String::from_utf8(ratchet_json(&list)).unwrap_or_default();
                if key != last_quarantine && consumer.check().is_ok() {
                    last_quarantine = key;
                    let ev = serde_json::json!({
                        "type": "ratchet_quarantine",
                        "data": { "placeholders": list }
                    });
                    if let Ok(s) = serde_json::to_string(&ev) {
                        host.on_emit_event(&s);
                    }
                }
            }
            Err(err) if err.code() == "fenced" => return,
            Err(err) => {
                let detail = ratchet_detail(&err);
                if detail != last_err {
                    last_err = detail.clone();
                    info!(detail = %detail, "ratchet: drain failed");
                }
            }
        }
        let (quit, woken) = signal.wait_next(poll);
        if quit {
            return;
        }
        rung = woken;
        if woken {
            let wait = doorbell_drain_wait(drained_at.elapsed());
            if !wait.is_zero() && signal.wait_quit(wait) {
                return;
            }
        }
    }
}

// --- Direct messages in the local log ---

/// Result of applying one direct [`RatchetRecord`] to a [`DmLog`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyRecordResult {
    Unchanged,
    Changed,
    /// Edit/delete arrived before its target message; caller should queue it.
    PendingChange(DmChange),
    /// Replayed record predates a history clear; caller should redact `key`
    /// from the archive.
    DroppedForRedaction(String),
}

/// What [`apply_ratchet_record`] looks up in a log. A long archive must not
/// search the whole log for each of its records.
pub struct DmLogIndex {
    by_key: HashMap<String, usize>,
    cleared: HashSet<String>,
    /// The oldest message of a log that has no room for older ones.
    oldest: Option<i64>,
}

impl DmLogIndex {
    #[must_use]
    pub fn of(log: &DmLog) -> Self {
        let mut by_key = HashMap::with_capacity(log.messages.len());
        for (i, e) in log.messages.iter().enumerate() {
            if e.protocol == RATCHET_PROTOCOL {
                let key = ratchet_semantic_key(&e.from_unique_id, &e.client_msg_id);
                by_key.entry(key).or_insert(i);
            }
        }
        let full = log.messages.len() >= DM_HISTORY_LOG_MAX;
        Self {
            by_key,
            cleared: log.cleared_keys.iter().cloned().collect(),
            oldest: log
                .messages
                .iter()
                .filter(|e| e.ttl == 0)
                .map(|e| e.sent_at)
                .min()
                .filter(|_| full),
        }
    }

    /// Match archive cleanup against the same deletion marks as replay.
    #[must_use]
    pub fn was_cleared(
        &self,
        log: &DmLog,
        key: &str,
        r: &RatchetRecord,
        replay: bool,
        now: i64,
    ) -> bool {
        !self.has(key) && (self.cleared.contains(key) || replay && deleted_by_date(log, r, now))
    }

    /// Whether the log has the message with this [`ratchet_semantic_key`].
    #[must_use]
    pub fn has(&self, key: &str) -> bool {
        self.by_key.contains_key(key)
    }
}

/// Whether the history of `log` was deleted while `r` was in the archive. What
/// came later stays, whatever its sender says about the time: it may have waited
/// at the server, and its entry in the log may have failed.
fn deleted_by_date(log: &DmLog, r: &RatchetRecord, now_unix: i64) -> bool {
    let stored_at = if r.stored_at > 0.0 {
        r.stored_at
    } else {
        r.sent_at
    };
    // A mark in the future was set by a wrong clock and says nothing.
    let trusted = log.cleared_at <= now_unix as f64 + 1.0;
    log.cleared_at > 0.0 && trusted && stored_at <= log.cleared_at
}

/// Merges one direct [`RatchetRecord`] into `log`, idempotently
/// (`App.applyRatchetRecord`). `replay`: it comes from the archive and was not
/// sent or received now. The caller limits the length of the log.
pub fn apply_ratchet_record(
    log: &mut DmLog,
    index: &mut DmLogIndex,
    r: &RatchetRecord,
    replay: bool,
    archive_server: &str,
    pending_changes: Vec<DmChange>,
    now_unix: i64,
) -> ApplyRecordResult {
    let is_change = r.purpose == DM_ACTION_EDIT || r.purpose == DM_ACTION_DELETE;
    let target = if is_change {
        r.reference.as_str()
    } else {
        r.logical_id.as_str()
    };
    let key = ratchet_semantic_key(&r.sender, target);
    let existing_idx = index.by_key.get(&key).copied();
    if index.was_cleared(log, &key, r, replay, now_unix) {
        let (_, _, erased) = ratchet_body_disappearing(&r.body);
        if !erased && r.purpose != DM_ACTION_DELETE {
            return ApplyRecordResult::DroppedForRedaction(key);
        }
        return ApplyRecordResult::Unchanged;
    }

    if is_change {
        // A later replay can already have the target in the log. It must
        // not restore an edit from before the clear or erase the newer target.
        if replay && deleted_by_date(log, r, now_unix) {
            return ApplyRecordResult::Unchanged;
        }
        if r.is_self && !r.status.is_empty() && r.status != "accepted" {
            return ApplyRecordResult::Unchanged;
        }
        let change = DmChange {
            action: r.purpose.clone(),
            reference: r.reference.clone(),
            from: r.sender.clone(),
            body: ratchet_body_text(&r.body),
            at: r.sent_at as i64,
        };
        if r.purpose == DM_ACTION_EDIT && change.body.trim().is_empty() {
            return ApplyRecordResult::Unchanged;
        }
        let Some(idx) = existing_idx else {
            return ApplyRecordResult::PendingChange(change);
        };
        let before = log.messages[idx].clone();
        reopen_redaction_for_late_edit(&mut log.messages[idx], &r.purpose);
        apply_dm_change_entry(&mut log.messages[idx], &change);
        log.messages[idx].enc_verified = true;
        log.messages[idx].enc_mode = "e2e".to_owned();
        return if log.messages[idx] != before {
            ApplyRecordResult::Changed
        } else {
            ApplyRecordResult::Unchanged
        };
    }

    let status = if r.status.is_empty() && !r.is_self {
        "received".to_owned()
    } else {
        r.status.clone()
    };
    if let Some(idx) = existing_idx {
        let e = &mut log.messages[idx];
        if e.status == status
            || (status == "pending"
                && matches!(e.status.as_str(), "accepted" | "rejected" | "aborted"))
        {
            return ApplyRecordResult::Unchanged;
        }
        e.status = status;
        return ApplyRecordResult::Changed;
    }

    if replay
        && ratchet_body_disappearing(&r.body).0 == 0
        && index
            .oldest
            .is_some_and(|oldest| r.sent_at as i64 <= oldest)
    {
        return ApplyRecordResult::Unchanged;
    }

    let mut entry = DmEntry {
        seq: log.messages.last().map_or(1, |m| m.seq.saturating_add(1)),
        from_unique_id: r.sender.clone(),
        body: ratchet_body_text(&r.body),
        sent_at: r.sent_at as i64,
        is_self: r.is_self,
        client_msg_id: r.logical_id.clone(),
        enc_verified: true,
        enc_mode: "e2e".to_owned(),
        protocol: RATCHET_PROTOCOL.to_owned(),
        key: r.key.clone(),
        status,
        ..Default::default()
    };
    if !apply_ratchet_disappearing_entry(log, &mut entry, r, now_unix) {
        return ApplyRecordResult::Unchanged;
    }
    if entry.ttl > 0 {
        entry.archive = archive_server.to_owned();
    }
    log.messages.push(entry);
    let last_idx = log.messages.len() - 1;
    index.by_key.insert(key, last_idx);
    for change in pending_changes {
        if change.from == r.sender {
            apply_dm_change_entry(&mut log.messages[last_idx], &change);
        }
    }
    ApplyRecordResult::Changed
}

#[allow(dead_code)]
fn _keep_quarantine_type_visible(_q: &RatchetQuarantine) {}
