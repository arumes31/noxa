//! Real E2EE direct-message and Olm Double Ratchet hooks (`HostE2eeHooks`)
//! wiring `noxa-client`'s `E2eeAppHook` + `RatchetAppHook` onto live
//! `ConnManager` connections, `DmTrustStore`, `PubKeyCache`, `DmDeviceCache`,
//! `OwnRevocationsStore`, `SignedRevocationsStore`, `RatchetSessionManager`,
//! and `"olm_pending"` doorbell consumption.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use noxa_client::KeyProtector;
use noxa_client::app::chat_tools::{ChatOutboxEntry, OUTBOX_STAY_QUEUED};
use noxa_client::app::{App, E2eeAppHook, RatchetAppHook};
use noxa_client::e2ee::{
    DeviceWarning, DmDeviceCache, DmHistoryHost, DmHistoryStore, DmTrustStore, DmTrustedDevice,
    E2eeDiagnostics, ERR_DM_DEVICES_UNVERIFIED, ERR_DM_IDENTITY_CHANGED, ERR_PEER_NO_E2E_KEY,
    KnownDevicesStore, LegacyDmReplay, MediaKeyEvent, OwnDeviceRevocations, OwnRevocationsStore,
    PEER_CONFIRMATION_TIMEOUT, PinTarget, PubKeyCache, RATCHET_CIPHER_DESCRIPTION,
    RevocationNoticeTracker, SignedRevocationsStore, UnreadableStore, UnreadableUpdate,
    apply_device_revocations, build_dm_copies, contact_safety_number, direct_message_ttl,
    hidden_devices, media_key_event_from_control, open_device_copy_with, open_dm,
    pinned_safety_number, seal_dm, sync_own_revocations_on_start, verify_dm_devices,
    without_own_revoked_devices, without_pinned_revocations, without_revoked_approvers,
};
use noxa_client::identity::Identity;
use noxa_client::identity_local_data::DeletionFence;
use noxa_client::ratchet::{
    ConversationSendResult, ERR_RATCHET_GUEST, ERR_RATCHET_SERVER_OUTDATED,
    ERR_RATCHET_UNAVAILABLE, OwnedStoreLocks, RATCHET_PROTOCOL, RatchetConfig,
    RatchetConnectionContext, RatchetConsumer, RatchetError, RatchetQuarantine, RatchetRecord,
    RatchetSessionHost, RatchetSessionManager, RatchetTransport, RatchetTrustResetStore,
    new_client_msg_id, ratchet_body_disappearing, ratchet_failure, ratchet_semantic_key, rfail,
};
use noxa_client::runtime::{BoxFuture, ConnError, ConnManager, SessionSnapshot};
use noxa_netproto::{
    ChatBroadcast, ChatSend, DM_ACTION_DELETE, DeviceInfo, Frame, KeyRequest, KeyResponse,
    MSG_KEY_REQUEST, MSG_KEY_RESPONSE, MSG_OLM_ADMISSION_REQUEST, MSG_OLM_ADMISSION_RESULT,
    MSG_OLM_DIRECTORY_REQUEST, MSG_OLM_DIRECTORY_RESULT, MessageType, OlmAdmissionRequest,
    OlmAdmissionResult, OlmDirectoryRequest, OlmDirectoryResult, REQUEST_RATE_LIMIT_MESSAGE,
    WireEncode, decode,
};
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::warn;
use zeroize::Zeroizing;

use crate::bridge::LocalRatchetBridgeEvent;

const KEY_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
const OLM_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// How long a message waits for the secure session after signing in.
const SEND_READY_WAIT: Duration = Duration::from_secs(15);

/// Purpose of the local records about messages that could not be decrypted.
pub const PURPOSE_UNREADABLE: &str = "unreadable";

/// Sentinel error returned when a legacy DM ciphertext has already been seen.
pub const ERR_LEGACY_DM_REPLAY: &str = "replayed legacy direct message";

/// Outcome of attempting to decrypt an incoming encrypted DM broadcast.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DmDecryptOutcome {
    /// Decrypted plaintext verified under pinned/trusted key material.
    Plaintext(String),
    /// Legacy DM ciphertext replay detected; caller must silently drop it.
    Replay,
    /// Multi-device DM sender key is not in local cache; caller should run
    /// [`HostE2eeHooks::decrypt_incoming_dm_async`] to verify via directory.
    NeedAsyncDeviceLookup,
}

type MediaKeyHandler = Arc<dyn Fn(String, MediaKeyEvent) + Send + Sync>;

struct PerTabCaches {
    pub_keys: PubKeyCache,
    dm_devices: DmDeviceCache,
    legacy_dms: LegacyDmReplay,
}

impl Default for PerTabCaches {
    fn default() -> Self {
        Self {
            pub_keys: PubKeyCache::new(),
            dm_devices: DmDeviceCache::new(),
            legacy_dms: LegacyDmReplay::new(),
        }
    }
}

struct TabRatchetEntry {
    cm: Arc<ConnManager>,
    mgr: Arc<RatchetSessionManager>,
}

struct LocalBridgeSink {
    tx: mpsc::UnboundedSender<LocalRatchetBridgeEvent>,
    repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
}

/// Live E2EE DM + Olm Double Ratchet hook coordinator for `noxa-cmd-client`.
///
/// Implements both [`E2eeAppHook`] (peer key directory fetch + strict TOFU
/// pinning + NaCl `seal_dm` / multi-device `build_dm_copies` + incoming DM
/// decryption) and [`RatchetAppHook`] (`RatchetSessionManager` backed by
/// `noxa-e2ee-ratchet`, `noxa-e2ee-durable`, `noxa-olmdir`, and
/// `noxa-admission`, plus `"olm_pending"` doorbell drain wakeups and archive
/// redaction).
pub struct HostE2eeHooks {
    config_dir: PathBuf,
    trust: Arc<DmTrustStore>,
    own_revocations: Arc<OwnRevocationsStore>,
    known_devices: KnownDevicesStore,
    signed_revocations: Arc<SignedRevocationsStore>,
    unreadable: UnreadableStore,
    revocation_notices: Arc<RevocationNoticeTracker>,
    fence: Arc<DeletionFence>,
    key_protector: Arc<dyn KeyProtector>,
    store_locks: Arc<OwnedStoreLocks>,
    app: Mutex<Weak<App>>,
    local_sink: Mutex<Option<LocalBridgeSink>>,
    tabs: Mutex<HashMap<String, Arc<PerTabCaches>>>,
    ratchets: Mutex<HashMap<String, TabRatchetEntry>>,
    olm_pending_count: AtomicU64,
    on_media_key: Mutex<Option<MediaKeyHandler>>,
    /// Pins a question about a changed key is running for.
    key_questions: Mutex<HashSet<PathBuf>>,
    /// Keeps the messages of each tab in order that wait for a secure session.
    waiting_sends: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    me: Weak<Self>,
}

/// The confirmed key changes whose old secure sessions must still go, read
/// from the contact pins of one connection.
struct PinResets {
    trust: Arc<DmTrustStore>,
    identity: Identity,
    addr: String,
}

impl RatchetTrustResetStore for PinResets {
    fn trust_reset(&self, principal: &str) -> Result<Option<String>, RatchetError> {
        self.trust
            .ratchet_reset_pending(&self.identity, &self.addr, principal)
            .map_err(RatchetError::uncoded)
    }

    fn trust_reset_done(&self, principal: &str, token: &str) -> Result<(), RatchetError> {
        self.trust
            .clear_ratchet_reset(&self.identity, &self.addr, principal, token)
            .map_err(RatchetError::uncoded)
    }
}

/// The turn of a message that waited for its secure session.
type SendTurn = tokio::sync::OwnedMutexGuard<()>;

impl HostE2eeHooks {
    /// Creates a real E2EE/Ratchet hook coordinator storing TOFU contact pins,
    /// device revocations, and durable Olm ratchet state under `config_dir`
    /// using the platform default [`KeyProtector`] (Windows DPAPI on Windows).
    #[must_use]
    pub fn new(config_dir: impl Into<PathBuf>, fence: Arc<DeletionFence>) -> Arc<Self> {
        Self::new_with_key_protector(
            config_dir,
            fence,
            noxa_client_win32::default_key_protector(),
        )
    }

    /// Creates a real E2EE/Ratchet hook coordinator with an explicit
    /// [`KeyProtector`] for durable Olm ratchet store encryption at rest.
    #[must_use]
    pub fn new_with_key_protector(
        config_dir: impl Into<PathBuf>,
        fence: Arc<DeletionFence>,
        key_protector: Arc<dyn KeyProtector>,
    ) -> Arc<Self> {
        let dir = config_dir.into();
        let trust = Arc::new(DmTrustStore::new(dir.clone(), Arc::clone(&fence)));
        Arc::new_cyclic(|me| Self {
            me: Weak::clone(me),
            key_questions: Mutex::new(HashSet::new()),
            waiting_sends: Mutex::new(HashMap::new()),
            config_dir: dir,
            trust,
            own_revocations: Arc::new(OwnRevocationsStore::new()),
            known_devices: KnownDevicesStore::default(),
            signed_revocations: Arc::new(SignedRevocationsStore::new()),
            unreadable: UnreadableStore::default(),
            revocation_notices: Arc::new(RevocationNoticeTracker::new()),
            fence,
            key_protector,
            store_locks: Arc::new(OwnedStoreLocks::new()),
            app: Mutex::new(Weak::new()),
            local_sink: Mutex::new(None),
            tabs: Mutex::new(HashMap::new()),
            ratchets: Mutex::new(HashMap::new()),
            olm_pending_count: AtomicU64::new(0),
            on_media_key: Mutex::new(None),
        })
    }

    /// Binds the owning `App` so on-demand `RatchetAppHook` calls (`is_ready`,
    /// `send_direct`, `send_group`) can resolve the live `Arc<ConnManager>` for
    /// a tab and initialize/rebind its `RatchetSessionManager`.
    pub fn bind_app(&self, app: &Arc<App>) {
        *self.app.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(app);
    }

    /// Attaches the dedicated lossless local bridge event sender so locally
    /// decrypted ratchet records flow directly into [`ClientUiBridge`] without
    /// ever passing through the untrusted `"event"` server stream or dropping
    /// on bounded server-event queue pressure.
    pub fn attach_local_bridge_sink(
        &self,
        tx: mpsc::UnboundedSender<LocalRatchetBridgeEvent>,
        repaint_ctx: Arc<Mutex<Option<egui::Context>>>,
    ) {
        *self
            .local_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(LocalBridgeSink { tx, repaint_ctx });
    }

    /// Takes the media keys every tab receives, together with the tab's ID.
    pub fn on_media_key(&self, handler: MediaKeyHandler) {
        *self
            .on_media_key
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(handler);
    }

    /// Number of `"olm_pending"` doorbells processed by this hook instance
    /// (useful for diagnostics and tests).
    #[must_use]
    pub fn olm_pending_count(&self) -> u64 {
        self.olm_pending_count.load(Ordering::Acquire)
    }

    /// Returns a reference to the TOFU contact trust store.
    #[must_use]
    pub fn trust_store(&self) -> &Arc<DmTrustStore> {
        &self.trust
    }

    /// Returns a reference to the persisted own-device revocations store.
    #[must_use]
    pub fn own_revocations_store(&self) -> &Arc<OwnRevocationsStore> {
        &self.own_revocations
    }

    /// Registers a pre-built [`RatchetSessionManager`] for `cm` (used by
    /// integration/regression tests to exercise archive redaction and lifecycle).
    #[doc(hidden)]
    pub fn install_ratchet_manager_for_test(
        &self,
        cm: Arc<ConnManager>,
        mgr: Arc<RatchetSessionManager>,
    ) {
        let key = Self::tab_key(&cm);
        let old = {
            let mut map = self.ratchets.lock().unwrap_or_else(PoisonError::into_inner);
            map.insert(key, TabRatchetEntry { cm, mgr })
        };
        if let Some(prev) = old {
            prev.mgr.close();
        }
    }

    fn tab_key(cm: &ConnManager) -> String {
        let tid = cm.tab_id();
        if tid.is_empty() {
            "default".to_owned()
        } else {
            tid.to_owned()
        }
    }

    fn caches_for(&self, cm: &ConnManager) -> Arc<PerTabCaches> {
        let key = Self::tab_key(cm);
        let mut map = self.tabs.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(PerTabCaches::default())),
        )
    }

    fn resolve_arc_cm(&self, cm: &ConnManager) -> Option<Arc<ConnManager>> {
        let tab_key = Self::tab_key(cm);
        if let Some(existing) = self
            .ratchets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&tab_key)
            .filter(|e| std::ptr::eq(Arc::as_ptr(&e.cm), cm))
            .map(|e| Arc::clone(&e.cm))
        {
            return Some(existing);
        }
        let app = self
            .app
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()?;
        if !cm.tab_id().is_empty()
            && let Some(found) = app.tab_cm_by_id(cm.tab_id())
            && std::ptr::eq(Arc::as_ptr(&found), cm)
        {
            return Some(found);
        }
        if let Some(active) = app.cm_load()
            && std::ptr::eq(Arc::as_ptr(&active), cm)
        {
            return Some(active);
        }
        None
    }

    /// The running session of `cm`; starts none.
    pub fn active_ratchet_consumer(&self, cm: &ConnManager) -> Option<Arc<RatchetConsumer>> {
        self.ratchet_manager_for(cm)?.ratchet_consumer_on(None).ok()
    }

    /// Ensures a `RatchetSessionManager` exists and is attached for `cm` when
    /// the server advertises Olm capability (`cm.capabilities().olm`), enforcing
    /// strict TLS binding (only permitting `loopback:{addr}` on actual loopback
    /// hosts), requiring a real `snap.device_id`, and replacing/rebinding when
    /// `cm` changes across reconnects (`Arc::ptr_eq`).
    pub fn ensure_ratchet_manager(
        self: &Arc<Self>,
        cm: &Arc<ConnManager>,
    ) -> Result<Arc<RatchetSessionManager>, String> {
        if !cm.capabilities().olm {
            return Err(ERR_RATCHET_SERVER_OUTDATED.to_owned());
        }
        let snap = cm.session_snapshot();
        if snap.keyless || snap.unique_id.is_empty() {
            return Err(ERR_RATCHET_GUEST.to_owned());
        }
        if snap.device_id.is_empty() {
            return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
        }
        let identity = cm.identity()?;
        let sec = cm.security_snapshot();
        let override_binding = if sec.fingerprint.is_empty() {
            if is_loopback_addr(&snap.addr) {
                format!("loopback:{}", snap.addr)
            } else {
                return Err(ERR_RATCHET_SERVER_OUTDATED.to_owned());
            }
        } else {
            String::new()
        };
        let tab_key = Self::tab_key(cm);

        let (mgr, replaced_old) = {
            let mut map = self.ratchets.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(existing) = map.get(&tab_key)
                && Arc::ptr_eq(&existing.cm, cm)
            {
                (Arc::clone(&existing.mgr), None)
            } else {
                let runtime = tokio::runtime::Handle::try_current()
                    .map_err(|_| ERR_RATCHET_UNAVAILABLE.to_owned())?;
                let host: Arc<dyn RatchetSessionHost> = Arc::new(ConnRatchetHost {
                    cm: Arc::clone(cm),
                    hooks: Arc::clone(self),
                    runtime,
                });
                let cfg = RatchetConfig {
                    dir: self.config_dir.join("ratchet"),
                    binding: override_binding,
                    poll: Duration::from_secs(5),
                    protection: None,
                    attempt_ttl: 300,
                };
                let created = Arc::new(RatchetSessionManager::new(
                    host,
                    Arc::clone(&self.fence),
                    Arc::clone(&self.store_locks),
                    true,
                    Some(cfg),
                ));
                let (hooks, tab) = (Arc::downgrade(self), cm.tab_id().to_owned());
                created.on_ratchet_control(Arc::new(move |control| {
                    let handler = hooks.upgrade().and_then(|hooks| {
                        let handler = hooks.on_media_key.lock();
                        handler.unwrap_or_else(PoisonError::into_inner).clone()
                    });
                    if let (Some(handler), Some(event)) =
                        (handler, media_key_event_from_control(&control))
                    {
                        handler(tab.clone(), event);
                    }
                }));
                let old = map.insert(
                    tab_key,
                    TabRatchetEntry {
                        cm: Arc::clone(cm),
                        mgr: Arc::clone(&created),
                    },
                );
                (created, old.map(|e| e.mgr))
            }
        };

        if let Some(old_mgr) = replaced_old {
            old_mgr.close();
        }

        let conn_id = snap.epoch.max(1);
        // Attaching again would take the session of a start that just ends.
        if !mgr.is_starting(conn_id) && mgr.ratchet_consumer_on(Some(conn_id)).is_err() {
            mgr.attach_connection(RatchetConnectionContext {
                conn_id,
                epoch: snap.epoch,
                identity: Some(identity),
                unique_id: snap.unique_id,
                device_id: snap.device_id,
                fingerprint: sec.fingerprint,
                keyless: snap.keyless,
                supports_olm: true,
            });
            if let Err(err) = mgr.start_ratchet_recorded(conn_id) {
                warn!(
                    error = %err,
                    "failed to start Olm ratchet archive (existing Go bbolt ratchet .db files are left untouched)"
                );
            }
        }
        Ok(mgr)
    }

    async fn ensure_manager_for_ref_async(
        self: &Arc<Self>,
        cm: &ConnManager,
    ) -> Result<Arc<RatchetSessionManager>, String> {
        if let Some(arc_cm) = self.resolve_arc_cm(cm) {
            let hooks = Arc::clone(self);
            return tokio::task::spawn_blocking(move || hooks.ensure_ratchet_manager(&arc_cm))
                .await
                .map_err(|e| format!("ratchet init task panicked: {e}"))?;
        }
        let key = Self::tab_key(cm);
        self.ratchets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&key)
            .filter(|e| std::ptr::eq(Arc::as_ptr(&e.cm), cm))
            .map(|e| Arc::clone(&e.mgr))
            .ok_or_else(|| ERR_RATCHET_UNAVAILABLE.to_owned())
    }

    /// The manager for a new message. Right after signing in the secure session
    /// is not there yet; nothing was sent then, so the message waits for it
    /// (`outboxStayQueued`), but only on this connection. Who had to wait holds
    /// the turn until the message is handed over, so that none overtakes it.
    async fn manager_for_send(
        self: &Arc<Self>,
        cm: &ConnManager,
    ) -> Result<(Arc<RatchetSessionManager>, Option<SendTurn>), String> {
        let epoch = cm.current_epoch();
        let deadline = Instant::now() + SEND_READY_WAIT;
        let line = {
            let mut lines = self
                .waiting_sends
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            Arc::clone(lines.entry(Self::tab_key(cm)).or_default())
        };
        let (turn, mut waited) = match Arc::clone(&line).try_lock_owned() {
            Ok(turn) => (turn, false),
            // Longer than one message waits, as those before it leave first.
            Err(_) => match tokio::time::timeout(2 * SEND_READY_WAIT, line.lock_owned()).await {
                Ok(turn) => (turn, true),
                Err(_) => return Err(ERR_RATCHET_UNAVAILABLE.to_owned()),
            },
        };
        loop {
            let made = self.ensure_manager_for_ref_async(cm).await;
            let waits = match &made {
                Ok(mgr) => {
                    let (reason, _) = mgr.ratchet_blocked_reason();
                    mgr.ratchet_consumer_on(None).is_err()
                        && (reason.is_empty() || reason.ends_with(ERR_RATCHET_UNAVAILABLE))
                }
                Err(err) => err == ERR_RATCHET_UNAVAILABLE,
            };
            if waited && !cm.is_epoch_active(epoch) {
                return Err(ERR_RATCHET_UNAVAILABLE.to_owned());
            }
            if !waits || Instant::now() >= deadline {
                return made.map(|mgr| (mgr, waited.then_some(turn)));
            }
            waited = true;
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The local log of the private messages of `cm`'s identity.
    pub(crate) fn dm_log_store(&self, cm: &ConnManager) -> Result<DmHistoryStore, String> {
        let app = self
            .app
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade()
            .ok_or("the app is closing")?;
        let dir = app.dm_history_dir()?;
        DmHistoryStore::for_identity(dir, &cm.identity()?, Arc::clone(&self.fence))
    }

    /// Fetches and strictly verifies `uid`'s signed E2EE key record against the
    /// TOFU pin store (`DmTrustStore`). Fails closed on any signature or pin
    /// verification error; never falls back to raw unverified keys.
    pub async fn fetch_and_verify_peer_key(
        &self,
        cm: &ConnManager,
        uid: &str,
    ) -> Result<Option<[u8; 32]>, String> {
        self.fetch_peer_key_on(cm, cm.current_epoch(), uid).await
    }

    /// The number to compare with `uid` and the key of its mark; `None` without
    /// a trusted key.
    pub async fn safety_number(&self, cm: &ConnManager, uid: &str) -> Option<(String, String)> {
        let key = self.fetch_and_verify_peer_key(cm, uid).await.ok()??;
        let record = self.caches_for(cm).pub_keys.record_for(uid, key);
        let own_uid = cm.session_snapshot().unique_id;
        let identity = cm.identity().ok()?;
        let (number, _) = contact_safety_number(&identity, &own_uid, uid, &key, &record)?;
        Some((number, self.comparison(cm, uid).ok()?))
    }

    /// [`E2eeDiagnostics::comparison`]: like a pin, one per own key, server and
    /// contact, and one per own account.
    fn comparison(&self, cm: &ConnManager, uid: &str) -> Result<String, String> {
        let snap = cm.session_snapshot();
        let pin = self
            .trust
            .peer_pin_path(&cm.identity()?, &snap.addr, uid)?
            .path;
        let pin = pin.file_stem().unwrap_or_default().to_string_lossy();
        Ok(format!("v2 {} {pin}", snap.unique_id))
    }

    /// Asks only the server of the connection `conn`: the next one must not
    /// learn who the user talked to, and its answer is about its own accounts.
    async fn fetch_peer_key_on(
        &self,
        cm: &ConnManager,
        conn: u64,
        uid: &str,
    ) -> Result<Option<[u8; 32]>, String> {
        let snap = snapshot_of(cm, conn)?;
        let caches = self.caches_for(cm);
        let identity = cm.identity()?;
        let addr = snap.addr.clone();

        if let Some(cached) = caches.pub_keys.get(uid) {
            let rec = caches.pub_keys.record_for(uid, cached);
            if !rec.is_empty()
                && self
                    .trust
                    .is_cached_record_trusted(&identity, &addr, uid, cached, &rec)
            {
                return Ok(Some(cached));
            }
            caches.pub_keys.forget_key(uid, cached);
        }

        let epoch = caches.pub_keys.epoch();
        let frame = cm
            .request_on(
                conn,
                MSG_KEY_REQUEST,
                MSG_KEY_RESPONSE,
                &KeyRequest {
                    unique_id: uid.to_owned(),
                    devices: false,
                },
                KEY_REQUEST_TIMEOUT,
            )
            .await
            .map_err(|e| e.to_string())?;
        let resp = decode::<KeyResponse>(Some(&frame)).map_err(|e| e.to_string())?;
        if resp.public_key.is_empty() {
            return Ok(None);
        }

        let target = self.trust.peer_pin_path(&identity, &addr, uid)?;
        let key = self
            .trust
            .verify_peer_record_at(uid, &resp.public_key, false, &target, None, || {})
            .inspect_err(|err| {
                if err == ERR_DM_IDENTITY_CHANGED {
                    self.ask_about_changed_key(cm, conn, uid, false);
                }
            })?;

        let _ = caches
            .pub_keys
            .put_at(uid, key, epoch, Some(&resp.public_key));
        Ok(Some(key))
    }

    /// Asks the user whether the changed key of `uid` may be trusted, once at
    /// a time per contact (`promptRatchetIdentity`). The contact stays blocked
    /// until the user says yes. A key the user declined is not asked about
    /// again for ten minutes, unless the user `requested` it.
    pub fn ask_about_changed_key(&self, cm: &ConnManager, conn: u64, uid: &str, requested: bool) {
        let (Some(me), Some(cm), Ok(runtime)) = (
            self.me.upgrade(),
            self.resolve_arc_cm(cm),
            tokio::runtime::Handle::try_current(),
        ) else {
            return;
        };
        let target = cm.identity().and_then(|identity| {
            self.trust
                .peer_pin_path(&identity, &snapshot_of(&cm, conn)?.addr, uid)
        });
        let Ok(target) = target else {
            return;
        };
        if !requested && self.trust.recently_declined(&target, uid) {
            return;
        }
        let mut asking = self
            .key_questions
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if !asking.insert(target.path.clone()) {
            return;
        }
        drop(asking);
        let uid = uid.to_owned();
        runtime.spawn(async move {
            if let Err(err) = me.confirm_changed_key(&cm, conn, &uid, &target).await {
                warn!(error = %err, "contact stays blocked: its key changed");
            }
            me.key_questions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&target.path);
        });
    }

    async fn confirm_changed_key(
        self: &Arc<Self>,
        cm: &Arc<ConnManager>,
        conn: u64,
        uid: &str,
        target: &PinTarget,
    ) -> Result<(), String> {
        let request = KeyRequest {
            unique_id: uid.to_owned(),
            devices: false,
        };
        let frame = cm
            .request_on(
                conn,
                MSG_KEY_REQUEST,
                MSG_KEY_RESPONSE,
                &request,
                KEY_REQUEST_TIMEOUT,
            )
            .await
            .map_err(|e| e.to_string())?;
        let record = decode::<KeyResponse>(Some(&frame))
            .map_err(|e| e.to_string())?
            .public_key;
        let (identity, own_uid) = (cm.identity()?, cm.session_snapshot().unique_id);
        let (me, target, uid) = (Arc::clone(self), target.clone(), uid.to_owned());
        let cm = Arc::clone(cm);
        // Waits for the answer of the user.
        tokio::task::spawn_blocking(move || {
            let wake = Arc::clone(&me);
            let ask = me.trust.confirmations().numbered_confirmer(
                Arc::new(move |_| wake.repaint()),
                PEER_CONFIRMATION_TIMEOUT,
                move |uid, key| Some(pinned_safety_number(&identity, &own_uid, uid, key)?.0),
            );
            let mut confirmed = false;
            me.trust
                .verify_peer_record_at(&uid, &record, true, &target, Some(&ask), || {
                    confirmed = true;
                })?;
            if confirmed {
                let caches = me.caches_for(&cm);
                caches.dm_devices.forget(&[&uid]);
                // The user may have signed in elsewhere before answering.
                if snapshot_of(&cm, conn).is_ok()
                    && let Some(mgr) = me.ratchet_manager_for(&cm)
                {
                    mgr.apply_ratchet_trust_reset(&uid);
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())?
    }

    fn ratchet_manager_for(&self, cm: &ConnManager) -> Option<Arc<RatchetSessionManager>> {
        self.ratchets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&Self::tab_key(cm))
            .filter(|e| std::ptr::eq(Arc::as_ptr(&e.cm), cm))
            .map(|e| Arc::clone(&e.mgr))
    }

    fn repaint(&self) {
        let sink = self
            .local_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sink) = sink.as_ref()
            && let Some(ctx) = sink
                .repaint_ctx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
        {
            ctx.request_repaint();
        }
    }

    async fn fetch_verified_dm_devices(
        &self,
        cm: &ConnManager,
        conn: u64,
        uid: &str,
        force: bool,
    ) -> Result<Vec<DmTrustedDevice>, String> {
        let snap = snapshot_of(cm, conn)?;
        let caches = self.caches_for(cm);
        let identity = cm.identity()?;
        let own_uid = if !snap.unique_id.is_empty() {
            snap.unique_id.clone()
        } else {
            identity.unique_id().unwrap_or_default()
        };
        let pin_target = if uid != own_uid {
            Some(self.trust.peer_pin_path(&identity, &snap.addr, uid)?)
        } else {
            None
        };

        let now = Instant::now();
        let (cached_opt, cache_epoch, cached_pin) = caches.dm_devices.get_pinned(uid, now);
        if !force && let Some(cached) = cached_opt {
            if uid == own_uid {
                let own_revoked =
                    self.own_revocations
                        .load(&self.trust, &identity, &snap.addr, &own_uid)?;
                return Ok(without_own_revoked_devices(cached, &own_revoked));
            }
            if let Some(ref target) = pin_target
                && let Err(err) = self
                    .trust
                    .cached_devices_still_pinned(&target.path, &cached_pin)
            {
                caches.dm_devices.forget(&[uid]);
                return Err(err);
            }
            return Ok(cached);
        }

        let frame = cm
            .request_on(
                conn,
                MSG_KEY_REQUEST,
                MSG_KEY_RESPONSE,
                &KeyRequest {
                    unique_id: uid.to_owned(),
                    devices: true,
                },
                KEY_REQUEST_TIMEOUT,
            )
            .await
            .map_err(|e| e.to_string())?;
        let resp = decode::<KeyResponse>(Some(&frame)).map_err(|e| e.to_string())?;
        if resp.devices.is_empty() {
            return Ok(Vec::new());
        }

        let (signing, encryption, verified_pin): (Vec<u8>, [u8; 32], String) = if uid == own_uid {
            let sig = noxa_auth::load_public_key(&identity.public_key)
                .map_err(|e| e.to_string())?
                .to_vec();
            let enc = identity.x25519_public()?;
            (sig, enc, String::new())
        } else {
            if resp.public_key.is_empty() {
                return Err(ERR_DM_DEVICES_UNVERIFIED.to_owned());
            }
            let target = pin_target
                .as_ref()
                .ok_or_else(|| "server identity unavailable".to_owned())?;
            let enc = self.trust.verify_peer_record_at(
                uid,
                &resp.public_key,
                false,
                target,
                None,
                || {},
            )?;
            let record =
                noxa_e2ee::parse_key_record(&resp.public_key, uid).map_err(|e| e.to_string())?;
            (record.signing_key.clone(), enc, record.fingerprint())
        };

        let stored_pins =
            self.signed_revocations
                .load_pins(&self.trust, &identity, &snap.addr, uid)?;
        let own_revoked = if uid == own_uid {
            self.own_revocations
                .load(&self.trust, &identity, &snap.addr, &own_uid)?
        } else {
            OwnDeviceRevocations::default()
        };

        let initial_list = without_revoked_approvers(&resp.devices, &stored_pins, &own_revoked);
        let mut devices = verify_dm_devices(uid, &signing, encryption, &initial_list)?;

        let consumer = self.active_ratchet_consumer(cm);
        let tab_key = Self::tab_key(cm);
        let (filtered, pins, events) = apply_device_revocations(
            &self.signed_revocations,
            &self.revocation_notices,
            &self.trust,
            Some(&identity),
            &snap.addr,
            &tab_key,
            uid,
            &devices,
            &resp.revocations,
            consumer.as_deref(),
        )?;
        for ev in events {
            if let Ok(json) = serde_json::to_string(&ev) {
                cm.emit("device_revoked", Value::String(json));
            }
        }
        devices = filtered;

        let reduced = without_revoked_approvers(&resp.devices, &pins, &own_revoked);
        if reduced.len() != initial_list.len() {
            let reverified = verify_dm_devices(uid, &signing, encryption, &reduced)?;
            devices = without_pinned_revocations(&reverified, &pins);
        }

        caches.dm_devices.put_pinned(
            uid,
            devices.clone(),
            cache_epoch,
            Instant::now(),
            &verified_pin,
        );
        if uid == own_uid {
            let devices = without_own_revoked_devices(devices, &own_revoked);
            // Those with the account's key are its computers: nobody else can
            // sign as one.
            let others: Vec<DmTrustedDevice> = devices
                .iter()
                .filter(|d| d.signing.as_slice() != signing && d.device_id != snap.device_id)
                .cloned()
                .collect();
            if let Err(err) =
                self.known_devices
                    .remember(&self.trust, &identity, &snap.addr, uid, &others)
            {
                // Kept in memory; the device page reports an unreadable record.
                warn!(error = %err, "devices: recording the verified devices failed");
            }
            Ok(devices)
        } else {
            let new = self.new_contact_devices(&identity, &snap.addr, uid, &devices);
            if !new.is_empty() {
                let event = serde_json::json!({"unique_id": uid, "devices": new});
                cm.emit("contact_new_devices", event);
            }
            Ok(devices)
        }
    }

    /// The verified `devices` of a contact that this desktop has not seen before.
    /// The first list is taken as it is, like the contact's key.
    fn new_contact_devices(
        &self,
        identity: &Identity,
        addr: &str,
        uid: &str,
        devices: &[DmTrustedDevice],
    ) -> Vec<DmTrustedDevice> {
        let known = self.known_devices.load(&self.trust, identity, addr, uid);
        let recorded = known.and_then(|known| match known {
            Some(known) => Ok(known),
            None => self
                .known_devices
                .remember(&self.trust, identity, addr, uid, devices)
                .map(|()| devices.to_vec()),
        });
        match recorded {
            Ok(known) => devices
                .iter()
                .filter(|d| {
                    !known.iter().any(|k| {
                        k.device_id == d.device_id && k.signing == d.signing && k.x25519 == d.x25519
                    })
                })
                .cloned()
                .collect(),
            Err(err) => {
                warn!(error = %err, "devices: the record of a contact's devices failed");
                Vec::new()
            }
        }
    }

    /// Reports what is really in use, never a fixed label (`e2eeDiagnostics`).
    async fn e2ee_diagnostics(
        &self,
        cm: &ConnManager,
        peer: &str,
    ) -> Result<E2eeDiagnostics, String> {
        let mut d = E2eeDiagnostics {
            peer_unique_id: peer.to_owned(),
            ..Default::default()
        };
        match self.active_ratchet_consumer(cm).map(|c| c.sticky_code()) {
            Some(code) if code.is_empty() => {
                d.cipher = RATCHET_CIPHER_DESCRIPTION.to_owned();
                d.protocol = RATCHET_PROTOCOL.to_owned();
                d.active = true;
            }
            Some(code) => {
                d.unavailable = format!(
                    "secure messaging needs recovery: Settings → Devices → Recover secure messaging ({code})"
                );
            }
            None => {
                let reason = self
                    .ratchets
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&Self::tab_key(cm))
                    .map(|e| e.mgr.ratchet_blocked_reason().0)
                    .filter(|reason| !reason.is_empty());
                d.unavailable = reason.unwrap_or_else(|| {
                    "secure messaging is not active on this connection".to_owned()
                });
            }
        }
        let caches = self.caches_for(cm);
        d.cached_peers = caches.pub_keys.len();
        (d.scope_keys, d.refused_keys, d.pending_key_pulls) = cm.scope_keys().stats();
        if !peer.is_empty()
            && let Some(key) = self.fetch_and_verify_peer_key(cm, peer).await?
        {
            let record = caches.pub_keys.record_for(peer, key);
            d.set_peer(
                &cm.identity()?,
                &cm.session_snapshot().unique_id,
                &key,
                &record,
            );
            d.comparison = self.comparison(cm, peer)?;
        }
        Ok(d)
    }

    fn is_trusted_sender_device_cached(
        &self,
        cm: &ConnManager,
        uid: &str,
        device_id: &str,
        key: [u8; 32],
        own_pub: [u8; 32],
    ) -> Result<bool, ()> {
        let identity = cm.identity().map_err(|_| ())?;
        let snap = cm.session_snapshot();
        let own_uid = if !snap.unique_id.is_empty() {
            snap.unique_id.clone()
        } else {
            identity.unique_id().unwrap_or_default()
        };
        if uid == own_uid && device_id == snap.device_id && !snap.device_id.is_empty() {
            return Ok(key == own_pub);
        }
        let caches = self.caches_for(cm);
        let (cached_opt, _, cached_pin) = caches.dm_devices.get_pinned(uid, Instant::now());
        let Some(cached) = cached_opt else {
            return Err(());
        };
        let devices = if uid == own_uid {
            let own_revoked = self
                .own_revocations
                .load(&self.trust, &identity, &snap.addr, &own_uid)
                .map_err(|_| ())?;
            without_own_revoked_devices(cached, &own_revoked)
        } else {
            let target = self
                .trust
                .peer_pin_path(&identity, &snap.addr, uid)
                .map_err(|_| ())?;
            if self
                .trust
                .cached_devices_still_pinned(&target.path, &cached_pin)
                .is_err()
            {
                caches.dm_devices.forget(&[uid]);
                return Ok(false);
            }
            cached
        };
        if let Some(d) = devices.iter().find(|d| d.device_id == device_id) {
            return Ok(d.x25519 == key);
        }
        Err(())
    }

    /// Decrypts an incoming legacy or per-device NaCl E2EE DM payload
    /// (`enc: true`, `direct: true`) with strict TOFU pin verification and
    /// legacy replay detection. Never falls back to unverified raw public keys.
    pub fn decrypt_incoming_dm_broadcast(
        &self,
        cm: &ConnManager,
        chat: &ChatBroadcast,
    ) -> Result<DmDecryptOutcome, String> {
        let identity = cm.identity()?;
        let (own_pub, own_priv_raw) = identity.x25519()?;
        let own_priv = Zeroizing::new(own_priv_raw);
        let snap = cm.session_snapshot();
        let own_uid = if !snap.unique_id.is_empty() {
            snap.unique_id.clone()
        } else {
            identity.unique_id().unwrap_or_default()
        };

        // Multi-device per-device copy broadcast (`dm_devices`).
        if !chat.recipient_device_id.is_empty() {
            let mut need_async = false;
            let opened = open_device_copy_with(chat, &snap.device_id, &own_priv, |u, d, k| {
                match self.is_trusted_sender_device_cached(cm, u, d, k, own_pub) {
                    Ok(trusted) => trusted,
                    Err(()) => {
                        need_async = true;
                        false
                    }
                }
            });
            if let Some(plain) = opened {
                return Ok(DmDecryptOutcome::Plaintext(plain));
            }
            if need_async {
                return Ok(DmDecryptOutcome::NeedAsyncDeviceLookup);
            }
            return Err("untrusted or undecryptable multi-device DM copy".to_owned());
        }

        let caches = self.caches_for(cm);
        let from_uid = chat.from_unique_id.as_str();
        let to_uid = chat.to_unique_id.as_str();
        let peer_uid = if from_uid == own_uid {
            to_uid
        } else {
            from_uid
        };

        let peer_key =
            if !chat.sender_public_key.is_empty() || !chat.recipient_public_key.is_empty() {
                let sender = self.trust.verify_message_key(
                    &identity,
                    &snap.addr,
                    from_uid,
                    &chat.sender_public_key,
                    &own_uid,
                    own_pub,
                );
                let recipient = self.trust.verify_message_key(
                    &identity,
                    &snap.addr,
                    to_uid,
                    &chat.recipient_public_key,
                    &own_uid,
                    own_pub,
                );
                match (sender, recipient) {
                    (Ok(s), Ok(r)) if from_uid == own_uid && s == own_pub => {
                        (!to_uid.is_empty()).then_some(r)
                    }
                    (Ok(s), Ok(r)) if to_uid == own_uid && r == own_pub => {
                        (!from_uid.is_empty()).then_some(s)
                    }
                    _ => None,
                }
            } else if !peer_uid.is_empty() {
                if let Some(cached) = caches.pub_keys.get(peer_uid) {
                    let rec = caches.pub_keys.record_for(peer_uid, cached);
                    if !rec.is_empty()
                        && self
                            .trust
                            .is_cached_record_trusted(&identity, &snap.addr, peer_uid, cached, &rec)
                    {
                        Some(cached)
                    } else {
                        caches.pub_keys.forget_key(peer_uid, cached);
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

        let peer_key = peer_key.ok_or_else(|| "peer E2EE public key unavailable".to_owned())?;
        let plain = open_dm(&chat.text, &peer_key, &own_priv)?;
        if !caches.legacy_dms.first(&chat.text) {
            return Ok(DmDecryptOutcome::Replay);
        }
        Ok(DmDecryptOutcome::Plaintext(plain))
    }

    /// Asynchronously decrypts a multi-device DM copy (`!chat.recipient_device_id.is_empty()`),
    /// refreshing the sender's verified device directory via
    /// [`E2eeAppHook::is_trusted_sender_device`] before calling
    /// [`open_device_copy_with`].
    pub async fn decrypt_incoming_dm_async(
        &self,
        cm: &ConnManager,
        chat: &ChatBroadcast,
    ) -> Result<String, String> {
        let identity = cm.identity()?;
        let (own_pub, own_priv_raw) = identity.x25519()?;
        let own_priv = Zeroizing::new(own_priv_raw);
        let snap = cm.session_snapshot();

        if chat.recipient_device_id.is_empty() {
            return match self.decrypt_incoming_dm_broadcast(cm, chat)? {
                DmDecryptOutcome::Plaintext(p) => Ok(p),
                DmDecryptOutcome::Replay => Err(ERR_LEGACY_DM_REPLAY.to_owned()),
                DmDecryptOutcome::NeedAsyncDeviceLookup => {
                    Err("peer E2EE public key unavailable".to_owned())
                }
            };
        }

        let Some(sender_key) = noxa_client::e2ee::parse_device_x25519(&chat.sender_device_key)
        else {
            return Err("invalid sender device public key".to_owned());
        };
        let trusted = self
            .is_trusted_sender_device(
                cm,
                &chat.from_unique_id,
                &chat.sender_device_id,
                sender_key,
                own_pub,
            )
            .await;
        if !trusted {
            return Err("untrusted sender device".to_owned());
        }
        open_device_copy_with(chat, &snap.device_id, &own_priv, |u, d, k| {
            u == chat.from_unique_id && d == chat.sender_device_id && k == sender_key
        })
        .ok_or_else(|| "multi-device DM decryption failed".to_owned())
    }

    /// Convenience wrapper decrypting a legacy DM broadcast with strict TOFU
    /// verification and legacy replay rejection.
    pub fn decrypt_incoming_dm(
        &self,
        cm: &ConnManager,
        from_uid: &str,
        to_uid: &str,
        sender_public_key: &str,
        recipient_public_key: &str,
        ciphertext_b64: &str,
    ) -> Result<String, String> {
        let chat = ChatBroadcast {
            from_unique_id: from_uid.to_owned(),
            to_unique_id: to_uid.to_owned(),
            sender_public_key: sender_public_key.to_owned(),
            recipient_public_key: recipient_public_key.to_owned(),
            text: ciphertext_b64.to_owned(),
            direct: true,
            enc: true,
            ..Default::default()
        };
        match self.decrypt_incoming_dm_broadcast(cm, &chat)? {
            DmDecryptOutcome::Plaintext(plain) => Ok(plain),
            DmDecryptOutcome::Replay => Err(ERR_LEGACY_DM_REPLAY.to_owned()),
            DmDecryptOutcome::NeedAsyncDeviceLookup => {
                Err("peer E2EE public key unavailable".to_owned())
            }
        }
    }

    /// Detaches the `RatchetSessionManager` and caches for `tab_id` without
    /// blocking on `RatchetSession::stop`; callers must close the returned
    /// manager off the UI / async worker thread.
    #[must_use]
    pub fn detach_tab(&self, tab_id: &str) -> Option<Arc<RatchetSessionManager>> {
        let key = if tab_id.is_empty() { "default" } else { tab_id };
        let removed_mgr = self
            .ratchets
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
            .map(|e| e.mgr);
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        self.waiting_sends
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key);
        removed_mgr
    }

    /// Closes and drops the `RatchetSessionManager` and caches for `tab_id` so
    /// background `ratchet-drain` threads and durable store handles do not leak
    /// when a tab closes.
    pub fn close_tab(&self, tab_id: &str) {
        if let Some(mgr) = self.detach_tab(tab_id) {
            mgr.close();
        }
    }

    /// Detaches `tab_id` immediately and offloads the blocking
    /// `RatchetSessionManager::close` onto `tokio::task::spawn_blocking` when a
    /// Tokio runtime is active.
    pub fn close_tab_nonblocking(&self, tab_id: &str) {
        if let Some(mgr) = self.detach_tab(tab_id) {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || mgr.close());
            } else {
                mgr.close();
            }
        }
    }

    /// Detaches all active `RatchetSessionManager` instances and clears per-tab
    /// caches without blocking.
    #[must_use]
    pub fn detach_all(&self) -> Vec<Arc<RatchetSessionManager>> {
        let managers = {
            let mut map = self.ratchets.lock().unwrap_or_else(PoisonError::into_inner);
            map.drain().map(|(_, e)| e.mgr).collect()
        };
        self.tabs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        managers
    }

    /// Shuts down all active `RatchetSessionManager` instances cleanly.
    pub fn close_all(&self) {
        for mgr in self.detach_all() {
            mgr.close();
        }
    }

    /// Asynchronously shuts down all active `RatchetSessionManager` instances
    /// by offloading their blocking `close()` calls onto Tokio's blocking pool.
    pub async fn close_all_async(&self) {
        let managers = self.detach_all();
        if managers.is_empty() {
            return;
        }
        let _ = tokio::task::spawn_blocking(move || {
            for mgr in managers {
                mgr.close();
            }
        })
        .await;
    }

    /// Erases persisted decrypted ratchet records for `peer` in `cm`'s durable
    /// store (`eraseClearedArchive` parity).
    pub fn erase_cleared_archive_on(&self, cm: &ConnManager, peer: &str, store: &DmHistoryStore) {
        let Some((identity, addr, principal)) = own_account(cm) else {
            return;
        };
        if peer.is_empty() || !store.belongs_to(&identity) {
            return;
        }
        if let Err(err) = self
            .unreadable
            .hide(&self.trust, &identity, &addr, &principal, peer)
        {
            warn!(error = %err, "ratchet: the unreadable messages of a deleted chat stay");
        }
        let Some(consumer) = self.active_ratchet_consumer(cm) else {
            return;
        };
        // The server account ID can differ from the local identity ID.
        if consumer.namespace().principal != principal {
            return;
        }
        let Ok(records) = consumer.history() else {
            return;
        };
        let Ok(log) = store.load(peer) else { return };
        let index = noxa_client::ratchet::DmLogIndex::of(&log);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let mut targets = BTreeSet::new();
        for r in records {
            if r.protocol != RATCHET_PROTOCOL || r.scope != "direct" || r.peer != peer {
                continue;
            }
            let (_, _, erased) = ratchet_body_disappearing(&r.body);
            if erased || r.purpose == DM_ACTION_DELETE {
                continue;
            }
            let key = dm_record_key(&r);
            if index.was_cleared(&log, &key, &r, true, now) {
                targets.insert(key);
            }
        }
        if !targets.is_empty()
            && let Err(err) = consumer.redact(&targets)
        {
            warn!(peer = %peer, error = %err, "ratchet: failed to erase cleared DM archive");
        }
    }

    /// Shows the messages that could not be decrypted, each once as new.
    fn emit_unreadable(&self, cm: &ConnManager, current: Vec<RatchetQuarantine>) {
        let history = self
            .active_ratchet_consumer(cm)
            .and_then(|consumer| consumer.history().ok())
            .unwrap_or_default();
        let read: HashSet<String> = history
            .into_iter()
            .map(|r| r.transport.delivery)
            .filter(|id| !id.is_empty())
            .collect();
        let Some((identity, addr, principal)) = own_account(cm) else {
            return;
        };
        let update = self
            .unreadable
            .update(
                &self.trust,
                &identity,
                &addr,
                &principal,
                current.clone(),
                &read,
            )
            .unwrap_or_else(|err| {
                warn!(error = %err, "ratchet: the record of unreadable messages failed");
                // Better counted again after a restart than never shown.
                UnreadableUpdate {
                    shown: current.into_iter().map(|q| (q, true)).collect(),
                    readable: Vec::new(),
                }
            });
        let gone = update.readable.into_iter().map(|q| (q, false, "readable"));
        let shown = update.shown.into_iter().map(|(q, new)| (q, new, ""));
        for (q, is_new, status) in gone.chain(shown) {
            // No sender can write this purpose: a manifest with it is refused.
            let record = RatchetRecord {
                protocol: RATCHET_PROTOCOL.to_owned(),
                purpose: PURPOSE_UNREADABLE.to_owned(),
                key: format!("unreadable:{}", q.id),
                is_self: q.sender == principal,
                sender: q.sender,
                scope: q.scope,
                peer: q.peer,
                conversation: q.conversation,
                sent_at: q.seen_at,
                transport: RatchetTransport {
                    delivery: q.id,
                    ..Default::default()
                },
                status: status.to_owned(),
                reason: q.code,
                ..Default::default()
            };
            self.emit_local_ratchet_record(cm, record, is_new);
        }
    }

    fn emit_local_ratchet_record(&self, cm: &ConnManager, rec: RatchetRecord, is_new: bool) {
        if rec.protocol != RATCHET_PROTOCOL {
            return;
        }
        let tab_id = Self::tab_key(cm);
        let sink_guard = self
            .local_sink
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(sink) = sink_guard.as_ref() {
            let _ = sink.tx.send(LocalRatchetBridgeEvent {
                tab_id,
                record: Box::new(rec),
                is_new,
            });
            if let Some(ctx) = sink
                .repaint_ctx
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .as_ref()
            {
                ctx.request_repaint();
            }
        } else if let Ok(val) = serde_json::to_value(&rec) {
            // Dedicated event name that ConnManager never emits from MSG_EVENT.
            cm.emit(
                "local_ratchet_message",
                serde_json::json!({
                    "record": val,
                    "is_new": is_new,
                }),
            );
        }
    }
}

impl E2eeAppHook for HostE2eeHooks {
    fn encrypt_legacy_dm<'a>(
        &'a self,
        cm: &'a ConnManager,
        target: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<ChatSend, String>> {
        Box::pin(async move {
            let identity = cm.identity()?;
            let (_own_pub, own_priv_raw) = identity.x25519()?;
            let own_priv = Zeroizing::new(own_priv_raw);
            let snap = cm.session_snapshot();
            let own_uid = if !snap.unique_id.is_empty() {
                snap.unique_id.clone()
            } else {
                identity.unique_id().unwrap_or_default()
            };

            let Some(peer_key) = self.fetch_peer_key_on(cm, snap.epoch, target).await? else {
                return Err(ERR_PEER_NO_E2E_KEY.to_owned());
            };

            if cm.capabilities().dm_devices {
                let recipient_devs = self
                    .fetch_verified_dm_devices(cm, snap.epoch, target, false)
                    .await?;
                let own_devs = if own_uid != target {
                    self.fetch_verified_dm_devices(cm, snap.epoch, &own_uid, false)
                        .await?
                } else {
                    Vec::new()
                };
                if !recipient_devs.is_empty() {
                    let sender_dev_id = snap.device_id.clone();
                    let copies = build_dm_copies(
                        text,
                        &own_priv,
                        &recipient_devs,
                        &own_devs,
                        &sender_dev_id,
                    )?;
                    if !copies.is_empty() {
                        return Ok(ChatSend {
                            to_unique_id: target.to_owned(),
                            enc: true,
                            client_msg_id: new_client_msg_id(),
                            copies,
                            ..Default::default()
                        });
                    }
                }
            }

            let blob = seal_dm(text, &peer_key, &own_priv)?;
            let caches = self.caches_for(cm);
            let recipient_record = caches.pub_keys.record_for(target, peer_key);
            if recipient_record.is_empty() {
                return Err("encryption identity changed during send; retry".to_owned());
            }
            Ok(ChatSend {
                to_unique_id: target.to_owned(),
                text: blob,
                enc: true,
                client_msg_id: new_client_msg_id(),
                recipient_public_key: recipient_record,
                ..Default::default()
            })
        })
    }

    fn lookup_peer_pub_key<'a>(
        &'a self,
        cm: &'a ConnManager,
        uid: &'a str,
    ) -> BoxFuture<'a, Option<[u8; 32]>> {
        self.lookup_peer_pub_key_on(cm, cm.current_epoch(), uid)
    }

    fn lookup_peer_pub_key_on<'a>(
        &'a self,
        cm: &'a ConnManager,
        epoch: u64,
        uid: &'a str,
    ) -> BoxFuture<'a, Option<[u8; 32]>> {
        Box::pin(async move { self.fetch_peer_key_on(cm, epoch, uid).await.ok().flatten() })
    }

    fn is_trusted_sender_device<'a>(
        &'a self,
        cm: &'a ConnManager,
        uid: &'a str,
        device_id: &'a str,
        key: [u8; 32],
        own_pub: [u8; 32],
    ) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let snap = cm.session_snapshot();
            let own_uid = if !snap.unique_id.is_empty() {
                snap.unique_id.clone()
            } else {
                cm.identity()
                    .ok()
                    .and_then(|id| id.unique_id().ok())
                    .unwrap_or_default()
            };
            if uid == own_uid && device_id == snap.device_id && !snap.device_id.is_empty() {
                return key == own_pub;
            }
            for force in [false, true] {
                let Ok(devices) = self
                    .fetch_verified_dm_devices(cm, snap.epoch, uid, force)
                    .await
                else {
                    return false;
                };
                if let Some(d) = devices.iter().find(|d| d.device_id == device_id) {
                    return d.x25519 == key;
                }
            }
            false
        })
    }

    fn dm_device_list<'a>(
        &'a self,
        cm: &'a ConnManager,
        uid: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<Vec<DmTrustedDevice>, String>> {
        self.dm_device_list_on(cm, cm.current_epoch(), uid, force)
    }

    fn dm_device_list_on<'a>(
        &'a self,
        cm: &'a ConnManager,
        epoch: u64,
        uid: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<Vec<DmTrustedDevice>, String>> {
        Box::pin(async move { self.fetch_verified_dm_devices(cm, epoch, uid, force).await })
    }

    fn remember_devices(
        &self,
        cm: &ConnManager,
        uid: &str,
        devices: &[DmTrustedDevice],
    ) -> Result<(), String> {
        self.known_devices
            .remember(
                &self.trust,
                &cm.identity()?,
                &cm.session_snapshot().addr,
                uid,
                devices,
            )
            .map_err(|e| format!("this desktop could not record the device: {e}"))
    }

    fn hidden_own_devices(
        &self,
        cm: &ConnManager,
        principal: &str,
        listed: &[DeviceInfo],
        trusted: Option<&[DmTrustedDevice]>,
    ) -> Result<Vec<(DmTrustedDevice, DeviceWarning)>, String> {
        let identity = cm.identity()?;
        let addr = cm.session_snapshot().addr;
        let Some(known) = self
            .known_devices
            .load(&self.trust, &identity, &addr, principal)?
        else {
            return Ok(Vec::new());
        };
        let own_revoked = self
            .own_revocations
            .load(&self.trust, &identity, &addr, principal)?;
        let pins = self
            .signed_revocations
            .load_pins(&self.trust, &identity, &addr, principal)?;
        Ok(hidden_devices(&known, listed, trusted, &own_revoked, &pins))
    }

    fn diagnostics<'a>(
        &'a self,
        cm: &'a ConnManager,
        peer: &'a str,
    ) -> BoxFuture<'a, Result<E2eeDiagnostics, String>> {
        Box::pin(self.e2ee_diagnostics(cm, peer))
    }

    fn forget_peer_pub_key(&self, cm: &ConnManager, uid: &str, rejected: [u8; 32]) {
        self.caches_for(cm).pub_keys.forget_key(uid, rejected);
    }

    fn forget_dm_devices(&self, cm: &ConnManager, peer_uid: &str, own_uid: &str) {
        let caches = self.caches_for(cm);
        if !peer_uid.is_empty() {
            caches.dm_devices.forget(&[peer_uid]);
        }
        if !own_uid.is_empty() && own_uid != peer_uid {
            caches.dm_devices.forget(&[own_uid]);
        }
    }

    fn dm_devices_active(&self, cm: &ConnManager) -> bool {
        cm.capabilities().dm_devices
    }
}

/// Companion [`RatchetAppHook`] wrapper backed by [`HostE2eeHooks`].
pub struct HostRatchetHook {
    hooks: Arc<HostE2eeHooks>,
}

impl HostRatchetHook {
    #[must_use]
    pub fn new(hooks: Arc<HostE2eeHooks>) -> Arc<Self> {
        Arc::new(Self { hooks })
    }

    /// Closes and cleans up the ratchet session and caches for `tab_id`.
    pub fn close_tab(&self, tab_id: &str) {
        self.hooks.close_tab(tab_id);
    }
}

impl RatchetAppHook for HostRatchetHook {
    fn is_configured(&self, cm: &ConnManager) -> bool {
        cm.capabilities().olm && !cm.is_guest_snapshot()
    }

    fn is_ready<'a>(&'a self, cm: &'a ConnManager) -> BoxFuture<'a, bool> {
        Box::pin(async move {
            let Ok(mgr) = self.hooks.ensure_manager_for_ref_async(cm).await else {
                return false;
            };
            mgr.ratchet_consumer_on(None).is_ok()
        })
    }

    fn blocked_reason<'a>(&'a self, cm: &'a ConnManager) -> BoxFuture<'a, String> {
        Box::pin(async move {
            match self.hooks.ensure_manager_for_ref_async(cm).await {
                Ok(mgr) => mgr.ratchet_blocked_reason().0,
                Err(err) => err,
            }
        })
    }

    fn send_direct<'a>(
        &'a self,
        cm: &'a ConnManager,
        pinned_epoch: Option<u64>,
        operation_id: &'a str,
        target: &'a str,
        text: &'a str,
        ttl: i64,
    ) -> BoxFuture<'a, Result<(), (String, bool)>> {
        Box::pin(async move {
            let (mgr, turn) = self.hooks.manager_for_send(cm).await.map_err(|err| {
                let waits = pinned_epoch.is_some() && err == ERR_RATCHET_UNAVAILABLE;
                let reason = if waits {
                    OUTBOX_STAY_QUEUED.to_owned()
                } else {
                    err
                };
                (reason, false)
            })?;
            let op_id = operation_id.to_owned();
            let peer = target.to_owned();
            let body = text.to_owned();
            let sender = Arc::clone(&mgr);
            let log = self.hooks.dm_log_store(cm);
            let res = tokio::task::spawn_blocking(move || {
                let ttl = if ttl == 0 {
                    timer_for_send(&sender, pinned_epoch, log, &peer, &op_id)?
                } else {
                    ttl
                };
                Ok::<_, String>(sender.send_ratchet_direct(pinned_epoch, &op_id, &peer, &body, ttl))
            })
            .await
            .map_err(|e| (format!("ratchet send task panicked: {e}"), false))?
            .map_err(|err| {
                if pinned_epoch.is_some() && mgr.ratchet_consumer_on(pinned_epoch).is_err() {
                    (OUTBOX_STAY_QUEUED.to_owned(), false)
                } else {
                    (err, false)
                }
            })?;
            drop(turn);
            match res {
                Ok(_) => Ok(()),
                Err(err) => {
                    let uncertain = err.committed.as_ref().is_some_and(|c| c.receipt.is_none());
                    // Only the outbox names the connection. Without a session
                    // nothing was sent, so its message waits for the next one.
                    if pinned_epoch.is_some()
                        && err.committed.is_none()
                        && mgr.ratchet_consumer_on(pinned_epoch).is_err()
                    {
                        return Err((OUTBOX_STAY_QUEUED.to_owned(), false));
                    }
                    Err((ratchet_failure(&err), uncertain))
                }
            }
        })
    }

    fn send_group<'a>(
        &'a self,
        cm: &'a ConnManager,
        group_id: &'a str,
        reference: &'a str,
        text: &'a str,
    ) -> BoxFuture<'a, Result<ConversationSendResult, String>> {
        Box::pin(async move {
            let (mgr, _turn) = self.hooks.manager_for_send(cm).await?;
            let gid = group_id.to_owned();
            let rref = reference.to_owned();
            let body = text.to_owned();
            tokio::task::spawn_blocking(move || mgr.send_ratchet_group(&gid, &rref, &body))
                .await
                .map_err(|e| format!("ratchet group send panicked: {e}"))?
        })
    }

    fn check_outbox_cancelable<'a>(
        &'a self,
        cm: &'a ConnManager,
        entry: &'a ChatOutboxEntry,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let snap = cm.session_snapshot();
            // Fail closed when disconnected (`!snap.connected`) because
            // `detach_state_locked` clears `caps.olm`; only skip when non-direct,
            // never attempted, guest, or connected to a server without Olm.
            if entry.scope != "direct"
                || !entry.attempted
                || snap.is_guest
                || (snap.connected && !snap.caps.olm)
            {
                return Ok(());
            }
            let consumer = if let Some(c) = self.hooks.active_ratchet_consumer(cm) {
                Some(c)
            } else {
                self.hooks
                    .ensure_manager_for_ref_async(cm)
                    .await
                    .ok()
                    .and_then(|mgr| mgr.ratchet_consumer_on(None).ok())
            };
            let Some(consumer) = consumer else {
                return Err(
                    "this message may still be delivered: connect to resolve it first, or remove it acknowledging that it may still arrive"
                        .to_owned(),
                );
            };
            let entry_id = entry.id.clone();
            let state = tokio::task::spawn_blocking(move || consumer.logical_state(&entry_id))
                .await
                .map_err(|e| format!("ratchet outbox check task panicked: {e}"))?
                .map_err(|e| ratchet_failure(&e))?;
            if state == "pending" {
                return Err(
                    "this message may still be delivered; retry to resolve it, or remove it acknowledging that it may still arrive"
                        .to_owned(),
                );
            }
            Ok(())
        })
    }

    fn erase_cleared_archive(&self, cm: &ConnManager, peer: &str, store: &DmHistoryStore) {
        self.hooks.erase_cleared_archive_on(cm, peer, store);
    }

    fn consumer(&self, cm: &ConnManager) -> Option<Arc<RatchetConsumer>> {
        self.hooks.active_ratchet_consumer(cm)
    }

    fn on_authenticated(&self, cm: &Arc<ConnManager>) {
        let hooks = Arc::clone(&self.hooks);
        let cm = Arc::clone(cm);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(move || {
                let _ = hooks.ensure_ratchet_manager(&cm);
            });
        } else {
            let _ = hooks.ensure_ratchet_manager(&cm);
        }
    }

    fn on_olm_pending(&self, cm: &Arc<ConnManager>) {
        self.hooks.olm_pending_count.fetch_add(1, Ordering::AcqRel);
        let hooks = Arc::clone(&self.hooks);
        let cm = Arc::clone(cm);
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn_blocking(move || {
                if let Ok(mgr) = hooks.ensure_ratchet_manager(&cm) {
                    mgr.ring_ratchet();
                }
            });
        } else if let Ok(mgr) = hooks.ensure_ratchet_manager(&cm) {
            mgr.ring_ratchet();
        }
    }

    fn on_device_revoked(
        &self,
        cm: &ConnManager,
        principal: &str,
        device_id: &str,
        signing_key: Option<&[u8; 32]>,
    ) -> Result<(), String> {
        let caches = self.hooks.caches_for(cm);
        if !principal.is_empty() {
            caches.dm_devices.forget(&[principal]);
        }
        let snap = cm.session_snapshot();
        if device_id.is_empty() || device_id == snap.device_id || principal.is_empty() {
            return Ok(());
        }
        let identity = cm.identity()?;
        self.hooks
            .own_revocations
            .record(
                &self.hooks.trust,
                &identity,
                &snap.addr,
                principal,
                device_id,
                signing_key,
            )
            .map_err(|e| {
                format!(
                    "this desktop could not record the revocation and may still send to the device: {e}"
                )
            })?;
        if let Some(consumer) = self.hooks.active_ratchet_consumer(cm)
            && let Err(err) = consumer.revoke_device(principal, device_id)
        {
            warn!(device_id = %device_id, error = %err, "ratchet: failed to record revoked device");
        }
        Ok(())
    }
}

struct ConnRatchetHost {
    cm: Arc<ConnManager>,
    hooks: Arc<HostE2eeHooks>,
    runtime: tokio::runtime::Handle,
}

impl ConnRatchetHost {
    /// Writes `records` into the local log. What a deleted history keeps out
    /// loses its text in the archive, also if this server was not connected
    /// when the history was deleted.
    fn log_direct_messages(
        &self,
        server: &str,
        records: &[RatchetRecord],
        replay: bool,
    ) -> BTreeSet<String> {
        let app = self
            .hooks
            .app
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .upgrade();
        let (Some(app), Ok(identity)) = (app, self.cm.identity()) else {
            return BTreeSet::new();
        };
        let dropped = app.project_ratchet_records(&identity, server, records, replay);
        if !dropped.is_empty() {
            let (hooks, cm) = (Arc::clone(&self.hooks), Arc::clone(&self.cm));
            let keys = dropped.clone();
            // Records can come from inside an operation of the archive.
            let erase = move || {
                let Some(consumer) = hooks.active_ratchet_consumer(&cm) else {
                    return;
                };
                if let Err(err) = consumer.redact(&keys) {
                    warn!(error = %err, "ratchet: the archive of a deleted chat stays");
                }
            };
            let erasing = std::thread::Builder::new()
                .name("ratchet-erase".to_owned())
                .spawn(erase);
            if let Err(err) = erasing {
                warn!(error = %err, "ratchet: the archive of a deleted chat stays");
            }
        }
        dropped
    }

    /// Sends one Olm request on exactly the login `conn_id` belongs to.
    fn olm_request(
        &self,
        conn_id: u64,
        send: MessageType,
        reply: MessageType,
        req: &impl WireEncode,
    ) -> Result<Frame, RatchetError> {
        // The connection ID is its epoch: an old session never asks a new server.
        self.runtime
            .block_on(
                self.cm
                    .request_on(conn_id, send, reply, req, OLM_REQUEST_TIMEOUT),
            )
            .map_err(|err| match err {
                ConnError::Server(e) if e.message == REQUEST_RATE_LIMIT_MESSAGE => {
                    RatchetError::wrapped("rate-limit", e.message)
                }
                ConnError::Server(e) => RatchetError::wrapped("unavailable", e.message),
                other => RatchetError::uncoded(other.to_string()),
            })
    }
}

impl RatchetSessionHost for ConnRatchetHost {
    fn key_protector(&self) -> Arc<dyn KeyProtector> {
        Arc::clone(&self.hooks.key_protector)
    }

    fn admission_request(
        &self,
        conn_id: u64,
        mut req: OlmAdmissionRequest,
    ) -> Result<Vec<u8>, RatchetError> {
        if req.request_id.is_empty() {
            req.request_id = new_client_msg_id();
        }
        let frame = self.olm_request(
            conn_id,
            MSG_OLM_ADMISSION_REQUEST,
            MSG_OLM_ADMISSION_RESULT,
            &req,
        )?;
        let out = decode::<OlmAdmissionResult>(Some(&frame))
            .ok()
            .filter(|out| out.request_id == req.request_id)
            .ok_or_else(|| RatchetError::uncoded("uncorrelated Olm admission result"))?;
        if !out.error.is_empty() {
            return Err(rfail(&out.error));
        }
        Ok(out.data.unwrap_or_default())
    }

    fn directory_request(
        &self,
        conn_id: u64,
        mut req: OlmDirectoryRequest,
    ) -> Result<OlmDirectoryResult, RatchetError> {
        // Claims keep their reserved request ID: it is the admitted claim ID.
        if req.request_id.is_empty() {
            req.request_id = new_client_msg_id();
        }
        let frame = self.olm_request(
            conn_id,
            MSG_OLM_DIRECTORY_REQUEST,
            MSG_OLM_DIRECTORY_RESULT,
            &req,
        )?;
        let out = decode::<OlmDirectoryResult>(Some(&frame))
            .ok()
            .filter(|out| out.request_id == req.request_id)
            .ok_or_else(|| RatchetError::uncoded("uncorrelated Olm directory result"))?;
        if !out.error.is_empty() {
            return Err(rfail(&out.error));
        }
        Ok(out)
    }

    fn device_key(
        &self,
        conn_id: u64,
        principal: &str,
        device: &str,
        fresh: bool,
    ) -> Result<[u8; 32], RatchetError> {
        // A device missing from the cached list may be newly linked: ask once more.
        let order: &[bool] = if fresh { &[true] } else { &[false, true] };
        for force in order {
            let devices = self
                .runtime
                .block_on(
                    self.hooks
                        .fetch_verified_dm_devices(&self.cm, conn_id, principal, *force),
                )
                .map_err(|e| {
                    if e == ERR_DM_IDENTITY_CHANGED {
                        let _in_runtime = self.runtime.enter();
                        self.hooks
                            .ask_about_changed_key(&self.cm, conn_id, principal, false);
                        RatchetError::wrapped("identity_changed", e)
                    } else if e == ERR_DM_DEVICES_UNVERIFIED
                        || e == noxa_e2ee::KeyRecordError.to_string()
                    {
                        RatchetError::wrapped("untrusted_device", e)
                    } else {
                        RatchetError::uncoded(e)
                    }
                })?;
            if let Some(found) = devices.into_iter().find(|d| d.device_id == device) {
                return Ok(found.signing);
            }
        }
        Err(rfail("untrusted_device"))
    }

    fn trust_reset_store(&self) -> Option<Arc<dyn RatchetTrustResetStore>> {
        Some(Arc::new(PinResets {
            trust: Arc::clone(&self.hooks.trust),
            identity: self.cm.identity().ok()?,
            addr: self.cm.session_snapshot().addr,
        }))
    }

    fn on_sync_own_revocations(&self, consumer: &RatchetConsumer) {
        let Some((identity, addr, principal)) = own_account(&self.cm) else {
            return;
        };
        sync_own_revocations_on_start(
            &self.hooks.own_revocations,
            &self.hooks.trust,
            &identity,
            &addr,
            &principal,
            consumer,
        );
    }

    fn on_project(&self, server: &str, records: &[RatchetRecord], is_new: bool, replay: bool) {
        let dropped = self.log_direct_messages(server, records, replay);
        if is_new {
            // Live new records also flow through `on_emit_event` after the
            // session-current check; only project durable history replay here.
            return;
        }
        for rec in records {
            if rec.scope == "direct" && dropped.contains(&dm_record_key(rec)) {
                continue;
            }
            self.hooks
                .emit_local_ratchet_record(&self.cm, rec.clone(), false);
        }
    }

    fn on_emit_event(&self, event_json: &str) {
        let Ok(val) = serde_json::from_str::<Value>(event_json) else {
            return;
        };
        let Some(kind) = val.get("type").and_then(Value::as_str) else {
            return;
        };
        let data = val.get("data").unwrap_or(&Value::Null);
        if kind == "ratchet_message" {
            let is_new = data.get("is_new").and_then(Value::as_bool).unwrap_or(true);
            if !is_new {
                // `on_project` already emitted `!is_new` records; skip here to
                // avoid double-emitting updates and duplicates.
                return;
            }
            if let Ok(rec) = serde_json::from_value::<RatchetRecord>(data.clone()) {
                self.hooks.emit_local_ratchet_record(&self.cm, rec, true);
            }
            return;
        }
        if kind == "ratchet_quarantine" {
            let copies = data.get("placeholders").cloned().unwrap_or_default();
            let copies = serde_json::from_value(copies).unwrap_or_default();
            self.hooks.emit_unreadable(&self.cm, copies);
            return;
        }
        // Other locally produced ratchet lifecycle notices travel on a
        // dedicated local event name, never on the untrusted `"event"` channel.
        self.cm
            .emit("local_ratchet_status", Value::String(event_json.to_owned()));
    }
}

/// The message that `r` is or changes.
fn dm_record_key(r: &RatchetRecord) -> String {
    let changes = r.purpose == "edit" || r.purpose == DM_ACTION_DELETE;
    let message = if changes { &r.reference } else { &r.logical_id };
    ratchet_semantic_key(&r.sender, message)
}

/// The time to live of the message `op_id` to `peer` (`direct_message_ttl`).
/// shortcut: reads the whole archive for each message, until the local log
/// gets the timer of every record as it arrives.
fn timer_for_send(
    mgr: &RatchetSessionManager,
    pinned_epoch: Option<u64>,
    log: Result<DmHistoryStore, String>,
    peer: &str,
    op_id: &str,
) -> Result<i64, String> {
    let records = mgr
        .ratchet_send_consumer(pinned_epoch)
        .and_then(|consumer| consumer.history())
        .map_err(|err| ratchet_failure(&err))?;
    let log = log.and_then(|log| log.load(peer)).map_err(|err| {
        format!(
            "the time after which messages in this chat disappear could not be read ({err}). Nothing was sent"
        )
    })?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|err| err.to_string())?;
    Ok(direct_message_ttl(
        &log,
        peer,
        op_id,
        &records,
        now.as_secs_f64(),
    ))
}

/// The identity, server and account of `cm`.
fn own_account(cm: &ConnManager) -> Option<(Identity, String, String)> {
    let identity = cm.identity().ok()?;
    let snap = cm.session_snapshot();
    let principal = if snap.unique_id.is_empty() {
        identity.unique_id().ok()?
    } else {
        snap.unique_id
    };
    Some((identity, snap.addr, principal))
}

/// The session of the connection `conn`, also after it ended: what is already
/// known about a contact stays usable.
fn snapshot_of(cm: &ConnManager, conn: u64) -> Result<SessionSnapshot, String> {
    let snap = cm.session_snapshot();
    (snap.epoch == conn)
        .then_some(snap)
        .ok_or_else(|| "the connection has changed".to_owned())
}

/// Returns `true` strictly when `addr`'s host component is `localhost` or a
/// loopback IP address (`127.0.0.0/8`, `::1`), with valid optional `:port`.
pub(crate) fn is_loopback_addr(addr: &str) -> bool {
    let trimmed = addr.trim();
    if trimmed.is_empty() {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        let Some((h, tail)) = rest.split_once(']') else {
            return false;
        };
        if !tail.is_empty() {
            let Some(port) = tail.strip_prefix(':') else {
                return false;
            };
            if port.is_empty()
                || !port.bytes().all(|b| b.is_ascii_digit())
                || port.parse::<u16>().is_err()
            {
                return false;
            }
        }
        return h.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
    }
    let host = if let Some((h, port)) = trimmed.rsplit_once(':') {
        if h.contains(':') {
            return trimmed.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
        }
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
        h
    } else {
        trimmed
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use noxa_client::app::ContactVerification;
    use noxa_client::runtime::{
        ConnConfig, DialedStream, TransportKind, read_frame_async, write_frame_async,
    };
    use noxa_client::security::safety_qr::{
        SAFETY_QR_SCHEME_ACCOUNT, SafetyScan, safety_qr_payload,
    };

    use super::*;

    /// A secure session of the old connection may still be at work while the
    /// next login is there already.
    #[tokio::test]
    async fn an_old_secure_session_never_asks_the_server_of_the_next_login() {
        let cm = ConnManager::new(ConnConfig {
            heartbeat_interval: Duration::ZERO,
            ..ConnConfig::default()
        });
        let attach = || {
            let (near, far) = tokio::io::duplex(64 * 1024);
            let epoch = cm.attach_stream(DialedStream {
                stream: Box::new(near),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            (epoch, far)
        };
        let (old, _first) = attach();
        let (new, mut second) = attach();
        let host = Arc::new(ConnRatchetHost {
            cm: Arc::clone(&cm),
            hooks: HostE2eeHooks::new(std::env::temp_dir(), Arc::new(DeletionFence::new())),
            runtime: tokio::runtime::Handle::current(),
        });
        let admission = || OlmAdmissionRequest {
            request_id: "00000000-0000-4000-8000-000000000001".to_owned(),
            action: "pending".to_owned(),
            ..OlmAdmissionRequest::default()
        };
        let asking = Arc::clone(&host);
        let request = admission();
        let refused = tokio::task::spawn_blocking(move || {
            let directory = asking.directory_request(old, OlmDirectoryRequest::default());
            let key = asking.device_key(old, "somebody", "their-device", true);
            (asking.admission_request(old, request), directory, key)
        });
        let (admitted, listed, key) = refused.await.unwrap();
        assert!(admitted.is_err() && listed.is_err() && key.is_err());
        // Nor does what a call of the old connection still looks up.
        let hooks = &host.hooks;
        let key = hooks.lookup_peer_pub_key_on(&cm, old, "somebody").await;
        let devices = hooks.dm_device_list_on(&cm, old, "somebody", true).await;
        assert!(key.is_none() && devices.is_err());

        // The first thing the new server hears is the new session.
        let request = admission();
        tokio::task::spawn_blocking(move || host.admission_request(new, request));
        let heard = tokio::time::timeout(Duration::from_secs(5), read_frame_async(&mut second));
        assert_eq!(
            heard.await.unwrap().unwrap().msg_type,
            MSG_OLM_ADMISSION_REQUEST.0
        );
        cm.close_now();
    }

    /// Right after signing in the device is not known yet, so there is no
    /// secure session. A message waits for it instead of failing.
    #[tokio::test]
    async fn a_message_right_after_the_login_waits_for_the_secure_session() {
        let dir = std::env::temp_dir().join(format!("noxa-early-send-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let me = Identity::generate("Me").unwrap();
        let cm = ConnManager::new(ConnConfig {
            tab_id: "tab-1".to_owned(),
            heartbeat_interval: Duration::ZERO,
            identity: Some(me.clone()),
            ..ConnConfig::default()
        });
        let session = |device: &str, olm: bool| {
            cm.configure_session_for_test(
                "127.0.0.1:9987",
                "cid-1",
                &me.unique_id().unwrap(),
                device,
                "legacy",
                noxa_client::runtime::ConnCapabilities {
                    olm,
                    ..Default::default()
                },
            );
        };
        let attach = || {
            let (near, far) = tokio::io::duplex(64 * 1024);
            cm.attach_stream(DialedStream {
                stream: Box::new(near),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            far
        };
        session("", true);
        let _first = attach();
        session("", true);
        let hooks = HostE2eeHooks::new(&dir, Arc::new(DeletionFence::new()));
        let app = App::with_config(noxa_client::app::AppConfig {
            config_dir: Some(dir.clone()),
            settings_path: Some(dir.join("settings.json")),
            ..Default::default()
        });
        app.register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Me", "", true);
        hooks.bind_app(&app);
        let (moment, limit) = (Duration::from_millis(300), Duration::from_secs(10));

        // A new connection in between: this message does not move over to it.
        let _second = {
            let send = hooks.manager_for_send(&cm);
            tokio::pin!(send);
            assert!(tokio::time::timeout(moment, &mut send).await.is_err());
            let next = attach();
            session("", true);
            let refused = tokio::time::timeout(limit, send).await.unwrap();
            assert_eq!(refused.err().unwrap(), ERR_RATCHET_UNAVAILABLE);
            next
        };
        // For the outbox that is no failure: its message stays queued.
        let outbox = HostRatchetHook::new(Arc::clone(&hooks));
        let epoch = Some(cm.current_epoch());
        let _third = {
            let mut send = outbox.send_direct(&cm, epoch, "op-1", "bob", "hi", 0);
            assert!(tokio::time::timeout(moment, &mut send).await.is_err());
            let next = attach();
            session("", true);
            let stays = tokio::time::timeout(limit, send).await.unwrap();
            assert_eq!(stays, Err((OUTBOX_STAY_QUEUED.to_owned(), false)));
            next
        };

        let send = hooks.manager_for_send(&cm);
        tokio::pin!(send);
        assert!(tokio::time::timeout(moment, &mut send).await.is_err());
        session("desktop", true);
        let (mgr, turn) = tokio::time::timeout(limit, send).await.unwrap().unwrap();
        assert!(mgr.ratchet_consumer_on(None).is_ok());
        // The next message does not overtake the one that waited.
        assert!(turn.is_some());
        {
            let next = hooks.manager_for_send(&cm);
            tokio::pin!(next);
            assert!(tokio::time::timeout(moment, &mut next).await.is_err());
            drop(turn);
            assert!(tokio::time::timeout(limit, next).await.unwrap().is_ok());
        }
        mgr.close();

        // Waiting does not help with a server that has no secure messages.
        session("desktop", false);
        let refused = tokio::time::timeout(Duration::from_secs(5), hooks.manager_for_send(&cm));
        let refused = refused.await.expect("an answer at once");
        assert_eq!(refused.err().unwrap(), ERR_RATCHET_SERVER_OUTDATED);
        cm.close_now();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A contact whose key changed stays blocked until the user trusts the
    /// new key; a refused key is not asked about again by itself.
    #[tokio::test]
    async fn a_changed_contact_key_is_used_only_after_the_user_trusts_it() {
        let dir = std::env::temp_dir().join(format!("noxa-key-question-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let me = Identity::generate("Me").unwrap();
        let cm = ConnManager::new(ConnConfig {
            tab_id: "tab-1".to_owned(),
            heartbeat_interval: Duration::ZERO,
            identity: Some(me.clone()),
            ..ConnConfig::default()
        });
        cm.configure_session_for_test(
            "127.0.0.1:9987",
            "cid-1",
            &me.unique_id().unwrap(),
            "desktop",
            "legacy",
            noxa_client::runtime::ConnCapabilities::default(),
        );
        let (near, mut far) = tokio::io::duplex(64 * 1024);
        let conn = cm.attach_stream(DialedStream {
            stream: Box::new(near),
            transport: TransportKind::TcpTls,
            remote_addr: None,
        });
        let record = |key: [u8; 32]| {
            let contact = Identity::generate("Bob").unwrap();
            let private = noxa_auth::load_private_key(&contact.private_key).unwrap();
            noxa_e2ee::sign_key_record("bob", &key, &private[..]).unwrap()
        };
        let listed = Arc::new(Mutex::new(record([1; 32])));
        let answer = Arc::clone(&listed);
        tokio::spawn(async move {
            while read_frame_async(&mut far).await.is_ok() {
                let response = KeyResponse {
                    unique_id: "bob".to_owned(),
                    public_key: answer.lock().unwrap().clone(),
                    ..KeyResponse::default()
                };
                let frame = noxa_netproto::encode(MSG_KEY_RESPONSE, &response).unwrap();
                write_frame_async(&mut far, &frame).await.unwrap();
            }
        });
        let hooks = HostE2eeHooks::new(&dir, Arc::new(DeletionFence::new()));
        let app = App::with_config(noxa_client::app::AppConfig {
            config_dir: Some(dir.clone()),
            settings_path: Some(dir.join("settings.json")),
            ..Default::default()
        });
        app.register_tab_with_cm(Arc::clone(&cm), "127.0.0.1:9987", "Me", "", true);
        hooks.bind_app(&app);
        let questions = hooks.trust_store().confirmations();
        let question = || async {
            for _ in 0..200 {
                if let Some(change) = questions.first() {
                    return Some(change);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            None
        };
        // The answer reaches the waiting task a moment later.
        let settled = || async {
            for _ in 0..500 {
                if hooks.key_questions.lock().unwrap().is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("the question did not end");
        };
        let lookup = || hooks.lookup_peer_pub_key_on(&cm, conn, "bob");
        assert_eq!(lookup().await, Some([1; 32]));

        *listed.lock().unwrap() = record([2; 32]);
        hooks.close_tab("tab-1");
        assert_eq!(lookup().await, None);
        let change = question().await.expect("the user is asked");
        assert_eq!(change.contact, "bob");
        assert_ne!(change.old_fingerprint, change.new_fingerprint);
        assert!(questions.answer(&change.request_id, false));
        settled().await;
        assert_eq!(lookup().await, None);
        assert!(hooks.key_questions.lock().unwrap().is_empty());

        hooks.ask_about_changed_key(&cm, conn, "bob", true);
        let change = question().await.expect("asked again on request");
        assert_eq!(lookup().await, None);
        assert!(questions.answer(&change.request_id, true));
        settled().await;
        assert_eq!(lookup().await, Some([2; 32]));
        // The old secure sessions go before the next message.
        let resets = PinResets {
            trust: Arc::clone(&hooks.trust),
            identity: me,
            addr: "127.0.0.1:9987".to_owned(),
        };
        let token = resets.trust_reset("bob").unwrap().expect("a reset waits");
        assert_eq!(token, change.new_fingerprint);
        resets.trust_reset_done("bob", "another").unwrap();
        assert!(resets.trust_reset("bob").unwrap().is_some());
        resets.trust_reset_done("bob", &token).unwrap();
        assert!(resets.trust_reset("bob").unwrap().is_none());
        cm.close_now();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn an_unreadable_message_is_reported_as_new_only_once() {
        let dir = std::env::temp_dir().join(format!("noxa-unreadable-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let identity = Identity::generate("me").unwrap();
        let event = serde_json::json!({
            "type": "ratchet_quarantine",
            "data": { "placeholders": [{
                "id": "d1", "sender": "eve", "peer": "eve", "scope": "direct",
                "code": "lost_key", "seen_at": 5.0,
            }] },
        })
        .to_string();
        // The second round is the next start of the app.
        for first in [true, false] {
            let cm = ConnManager::new(ConnConfig {
                identity: Some(identity.clone()),
                ..ConnConfig::default()
            });
            cm.configure_session_for_test(
                "127.0.0.1:9987",
                "c1",
                "me",
                "desktop",
                "legacy",
                Default::default(),
            );
            let hooks = HostE2eeHooks::new(&dir, Arc::new(DeletionFence::new()));
            let (tx, mut rx) = mpsc::unbounded_channel();
            hooks.attach_local_bridge_sink(tx, Arc::default());
            let host = ConnRatchetHost {
                cm,
                hooks,
                runtime: tokio::runtime::Handle::current(),
            };
            host.on_emit_event(&event);
            host.on_emit_event(&event);
            for new in [first, false] {
                let sent = rx.try_recv().unwrap();
                assert_eq!(sent.is_new, new);
                assert_eq!(sent.record.purpose, PURPOSE_UNREADABLE);
                assert_eq!(sent.record.peer, "eve");
                assert_eq!(sent.record.transport.delivery, "d1");
                assert!(sent.record.body.is_empty() && !sent.record.is_self);
            }
            assert!(rx.try_recv().is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The answers of a server to one admission and one directory request.
    async fn answers(
        admission: impl FnOnce(String) -> Frame + Send + 'static,
        directory: impl FnOnce(String) -> Frame + Send + 'static,
    ) -> (Result<Vec<u8>, String>, Result<OlmDirectoryResult, String>) {
        let cm = ConnManager::new(ConnConfig {
            heartbeat_interval: Duration::ZERO,
            ..ConnConfig::default()
        });
        let (near, mut far) = tokio::io::duplex(64 * 1024);
        let epoch = cm.attach_stream(DialedStream {
            stream: Box::new(near),
            transport: TransportKind::TcpTls,
            remote_addr: None,
        });
        tokio::spawn(async move {
            let frame = read_frame_async(&mut far).await.unwrap();
            let asked = noxa_netproto::decode_olm_admission_request(Some(&frame)).unwrap();
            let answer = admission(asked.request_id);
            write_frame_async(&mut far, &answer).await.unwrap();
            let frame = read_frame_async(&mut far).await.unwrap();
            let asked = noxa_netproto::decode_olm_directory_request(Some(&frame)).unwrap();
            let answer = directory(asked.request_id);
            write_frame_async(&mut far, &answer).await.unwrap();
            // Open until the client is done.
            let _ = read_frame_async(&mut far).await;
        });
        let host = ConnRatchetHost {
            cm: Arc::clone(&cm),
            hooks: HostE2eeHooks::new(std::env::temp_dir(), Arc::new(DeletionFence::new())),
            runtime: tokio::runtime::Handle::current(),
        };
        let results = tokio::task::spawn_blocking(move || {
            // As the consumer sends them: without a request ID.
            let admitted = host.admission_request(
                epoch,
                OlmAdmissionRequest {
                    action: "deliveries".to_owned(),
                    account_epoch: 1,
                    ..OlmAdmissionRequest::default()
                },
            );
            let listed = host.directory_request(
                epoch,
                OlmDirectoryRequest {
                    action: "own_state".to_owned(),
                    ..OlmDirectoryRequest::default()
                },
            );
            (
                admitted.map_err(|e| e.code().to_owned()),
                listed.map_err(|e| e.code().to_owned()),
            )
        })
        .await
        .unwrap();
        cm.close_now();
        results
    }

    fn admission(request_id: String, error: &str) -> Frame {
        let answer = OlmAdmissionResult {
            request_id,
            action: "deliveries".to_owned(),
            error: error.to_owned(),
            data: Some(br#"{"items":[]}"#.to_vec()),
        };
        noxa_netproto::encode(MSG_OLM_ADMISSION_RESULT, &answer).unwrap()
    }

    fn directory(request_id: String, error: &str) -> Frame {
        let answer = OlmDirectoryResult {
            request_id,
            action: "own_state".to_owned(),
            error: error.to_owned(),
            key_id: "key".to_owned(),
            ..OlmDirectoryResult::default()
        };
        noxa_netproto::encode(MSG_OLM_DIRECTORY_RESULT, &answer).unwrap()
    }

    fn refusal(origin: MessageType, message: &str) -> Frame {
        let answer = noxa_netproto::Error {
            message: message.to_owned(),
            origin_type: origin.0,
            ..noxa_netproto::Error::default()
        };
        noxa_netproto::encode(noxa_netproto::MSG_ERROR, &answer).unwrap()
    }

    #[tokio::test]
    async fn olm_answers_are_unpacked_and_belong_to_their_request() {
        let (admitted, listed) = answers(|id| admission(id, ""), |id| directory(id, "")).await;
        assert_eq!(admitted.unwrap(), br#"{"items":[]}"#);
        assert_eq!(listed.unwrap().key_id, "key");

        // The answer to another request is not taken, whatever it says.
        let other = || "00000000-0000-4000-8000-000000000001".to_owned();
        let (admitted, listed) = answers(
            move |_| admission(other(), ""),
            move |_| directory(other(), ""),
        )
        .await;
        assert_eq!((admitted, listed), (Err(String::new()), Err(String::new())));

        // The error inside an answer wins over its data.
        let (admitted, listed) = answers(
            |id| admission(id, "revoked"),
            |id| directory(id, "exhausted"),
        )
        .await;
        assert_eq!(admitted, Err("revoked".to_owned()));
        assert_eq!(listed, Err("exhausted".to_owned()));

        // Only the rate limit is worth another try.
        let (admitted, listed) = answers(
            |_| refusal(MSG_OLM_ADMISSION_REQUEST, REQUEST_RATE_LIMIT_MESSAGE),
            |_| refusal(MSG_OLM_DIRECTORY_REQUEST, "no"),
        )
        .await;
        assert_eq!(admitted, Err("rate-limit".to_owned()));
        assert_eq!(listed, Err("unavailable".to_owned()));
    }

    #[test]
    fn is_loopback_addr_enforces_strict_ipv6_brackets_and_ports() {
        assert!(is_loopback_addr("[::1]:12333"));
        assert!(is_loopback_addr("[::1]"));
        assert!(is_loopback_addr("::1"));
        assert!(is_loopback_addr("127.0.0.1:12333"));
        assert!(is_loopback_addr("127.0.0.1"));
        assert!(is_loopback_addr("localhost:12333"));
        assert!(is_loopback_addr("localhost"));

        assert!(!is_loopback_addr("[::1]evil.example.com:9987"));
        assert!(!is_loopback_addr("[localhost].evil.com:443"));
        assert!(!is_loopback_addr("[localhost]:443"));
        assert!(!is_loopback_addr("localhost:"));
        assert!(!is_loopback_addr("[::1]:"));
        assert!(!is_loopback_addr("[::1]:99999"));
        assert!(!is_loopback_addr("127.0.0.1:"));
        assert!(!is_loopback_addr("127.0.0.1:99999"));
        assert!(!is_loopback_addr("127.0.0.1:+80"));
        assert!(!is_loopback_addr(""));
    }

    #[test]
    fn a_contact_with_a_new_device_or_a_new_key_is_noticed_until_acknowledged() {
        let dir = std::env::temp_dir().join(format!("noxa-new-device-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let hooks = HostE2eeHooks::new(&dir, Arc::new(DeletionFence::new()));
        let me = Identity::generate("me").unwrap();
        let addr = "127.0.0.1:9987";
        let device = |id: &str, key: u8| DmTrustedDevice {
            device_id: id.to_owned(),
            kind: String::new(),
            x25519: [key; 32],
            signing: [key; 32],
            first: false,
        };
        let new =
            |devices: &[DmTrustedDevice]| hooks.new_contact_devices(&me, addr, "ben", devices);
        let first = [device("desktop", 1), device("phone", 2)];
        assert!(new(&first).is_empty());
        // Another device, and a known ID with another key, until acknowledged.
        let later = [device("desktop", 1), device("phone", 3), device("web", 4)];
        for _ in 0..2 {
            assert_eq!(new(&later), later[1..]);
        }
        assert!(
            hooks
                .new_contact_devices(&me, addr, "ada", &later)
                .is_empty()
        );
        let seen = &later[1..2];
        let (trust, known) = (&hooks.trust, &hooks.known_devices);
        known.remember(trust, &me, addr, "ben", seen).unwrap();
        assert_eq!(new(&later), later[2..]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Both sides see the same number, only that number counts as compared,
    /// and a contact with another key is not shown as compared.
    #[tokio::test]
    async fn a_contact_counts_as_compared_only_with_the_number_that_was_shown() {
        let base = std::env::temp_dir().join(format!("noxa-compare-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let names = ["ada", "ben"];
        let ids = names.map(|name| Identity::generate(name).unwrap());
        let record = |i: usize, id: &Identity| {
            let private = noxa_auth::load_private_key(&id.private_key).unwrap();
            let key = id.x25519_public().unwrap();
            noxa_e2ee::sign_key_record(names[i], &key, &private[..]).unwrap()
        };
        let listed = Arc::new(Mutex::new([record(0, &ids[0]), record(1, &ids[1])]));
        let second = Identity::generate("ada").unwrap();
        let ben_now = Mutex::new(ids[1].clone());
        let ada_hooks = Mutex::new(Vec::new());
        let side = |i: usize, run: &str| {
            let dir = base.join(format!("{}{run}", names[i]));
            let settings = base.join(format!("{}.json", names[i]));
            let hooks = HostE2eeHooks::new(&dir, Arc::new(DeletionFence::new()));
            let me = match i {
                0 => {
                    ada_hooks.lock().unwrap().push(Arc::clone(&hooks));
                    if run == "-second" {
                        second.clone()
                    } else {
                        ids[0].clone()
                    }
                }
                _ => ben_now.lock().unwrap().clone(),
            };
            let app = App::with_config(noxa_client::app::AppConfig {
                settings: noxa_client::settings::load_settings_at(&settings),
                settings_path: Some(settings),
                config_dir: Some(dir),
                e2ee_hook: Some(Arc::clone(&hooks) as Arc<dyn E2eeAppHook>),
                ..Default::default()
            });
            hooks.bind_app(&app);
            let cm = ConnManager::new(ConnConfig {
                heartbeat_interval: Duration::ZERO,
                identity: Some(me),
                ..ConnConfig::default()
            });
            let caps = noxa_client::runtime::ConnCapabilities::default();
            let addr = match run {
                "-elsewhere" => "127.0.0.2:9987",
                _ => "127.0.0.1:9987",
            };
            cm.configure_session_for_test(addr, "cid-1", names[i], "desktop", "legacy", caps);
            let (near, mut far) = tokio::io::duplex(64 * 1024);
            cm.attach_stream(DialedStream {
                stream: Box::new(near),
                transport: TransportKind::TcpTls,
                remote_addr: None,
            });
            let answer = Arc::clone(&listed);
            tokio::spawn(async move {
                while read_frame_async(&mut far).await.is_ok() {
                    let response = KeyResponse {
                        unique_id: names[1 - i].to_owned(),
                        public_key: answer.lock().unwrap()[1 - i].clone(),
                        ..KeyResponse::default()
                    };
                    let frame = noxa_netproto::encode(MSG_KEY_RESPONSE, &response).unwrap();
                    write_frame_async(&mut far, &frame).await.unwrap();
                }
            });
            let tab = app.register_tab_with_cm(Arc::clone(&cm), addr, names[i], "", true);
            (app, tab, cm)
        };
        let (ada, tab, ada_cm) = side(0, "");
        let (ben, ben_tab, ben_cm) = side(1, "");
        let shown = ada.e2ee_diagnostics_for_tab(&tab, "ben").await.unwrap();
        let bens = ben.e2ee_diagnostics_for_tab(&ben_tab, "ada").await.unwrap();
        assert_eq!(shown.safety_number.split_whitespace().count(), 12);
        assert_eq!(shown.safety_number, bens.safety_number);
        assert_eq!(shown.safety_account_digest, bens.safety_account_digest);
        assert!(shown.safety_qr.starts_with("data:image/png;base64,"));
        assert!(!shown.active && !shown.unavailable.is_empty());

        assert_eq!(
            ada.contact_verification(&shown),
            ContactVerification::Unverified
        );
        let other = ada.verify_contact_for_tab(&tab, "ben", "00000 00000").await;
        assert!(other.is_err());
        assert_eq!(
            ada.contact_verification(&shown),
            ContactVerification::Unverified
        );
        let number = &shown.safety_number;
        ada.verify_contact_for_tab(&tab, "ben", number)
            .await
            .unwrap();
        assert_eq!(
            ada.contact_verification(&shown),
            ContactVerification::Verified
        );
        // Without the contact's key there is nothing to warn about.
        let unknown = E2eeDiagnostics {
            peer_unique_id: "ben".to_owned(),
            ..E2eeDiagnostics::default()
        };
        assert_eq!(
            ada.contact_verification(&unknown),
            ContactVerification::Unavailable
        );

        // Ben scans what Ada's window shows, first a forged one.
        let code = |digest: &str| {
            let digest = hex_bytes(digest);
            safety_qr_payload(SAFETY_QR_SCHEME_ACCOUNT, "ada", "ben", &digest).unwrap()
        };
        let forged = code(&"ab".repeat(32));
        let scan = ben
            .verify_contact_scan_for_tab(&ben_tab, "ada", &forged)
            .await;
        assert_eq!(scan, Ok(SafetyScan::Mismatch));
        assert_eq!(
            ben.contact_verification(&bens),
            ContactVerification::Unverified
        );
        let real = code(&shown.safety_account_digest);
        let scan = ben
            .verify_contact_scan_for_tab(&ben_tab, "ada", &real)
            .await;
        assert_eq!(scan, Ok(SafetyScan::Match));
        assert_eq!(
            ben.contact_verification(&bens),
            ContactVerification::Verified
        );

        // The same contact on another server or with another own identity is
        // compared on its own, and neither mark replaces the other.
        for run in ["-elsewhere", "-second"] {
            let (other, tab, cm) = side(0, run);
            let now = other.e2ee_diagnostics_for_tab(&tab, "ben").await.unwrap();
            assert_eq!(
                other.contact_verification(&now),
                ContactVerification::Unverified
            );
            other
                .verify_contact_for_tab(&tab, "ben", &now.safety_number)
                .await
                .unwrap();
            for number in [&now, &shown] {
                assert_eq!(
                    other.contact_verification(number),
                    ContactVerification::Verified
                );
            }
            cm.close_now();
        }

        // Neither the bare number of older versions nor their code counts.
        let old = |s: &mut noxa_client::settings::Settings| {
            s.e2ee_verified.clear();
            s.e2ee_verified.insert("ben".to_owned(), number.clone());
        };
        ada.update_settings(old).unwrap();
        assert_eq!(
            ada.contact_verification(&shown),
            ContactVerification::Outdated
        );
        let own = noxa_client::security::safety_qr::SAFETY_QR_SCHEME_PAIRWISE;
        let code = safety_qr_payload(own, "ben", "ada", &hex_bytes(&"ab".repeat(32))).unwrap();
        let scan = ada.verify_contact_scan_for_tab(&tab, "ben", &code).await;
        assert_eq!(scan, Ok(SafetyScan::OtherScheme));
        ada.verify_contact_for_tab(&tab, "ben", number)
            .await
            .unwrap();
        assert_eq!(
            ada.contact_verification(&shown),
            ContactVerification::Verified
        );

        // The real key of Ben, signed by a stranger: to a computer that never
        // saw Ben the record is fine, but the number is another one.
        let stranger = Identity::generate("ben").unwrap();
        let private = noxa_auth::load_private_key(&stranger.private_key).unwrap();
        let key = ids[1].x25519_public().unwrap();
        let forged = noxa_e2ee::sign_key_record("ben", &key, &private[..]).unwrap();
        listed.lock().unwrap()[1] = forged;
        let (fooled, fooled_tab, cm) = side(0, "-fooled");
        let now = fooled
            .e2ee_diagnostics_for_tab(&fooled_tab, "ben")
            .await
            .unwrap();
        assert_eq!(now.safety_number.split_whitespace().count(), 12);
        assert_ne!(now.safety_number, bens.safety_number);
        assert_eq!(
            fooled.contact_verification(&now),
            ContactVerification::Changed
        );
        cm.close_now();

        // The server lists another key for Ben: nothing is shown or accepted.
        ben_cm.close_now();
        *ben_now.lock().unwrap() = Identity::generate("ben").unwrap();
        listed.lock().unwrap()[1] = record(1, &ben_now.lock().unwrap());
        let (ben, ben_tab, ben_cm) = side(1, "-new");
        let bens = ben.e2ee_diagnostics_for_tab(&ben_tab, "ada").await.unwrap();
        ada_cm.close_now();
        let (again, tab, cm) = side(0, "");
        assert!(again.e2ee_diagnostics_for_tab(&tab, "ben").await.is_err());
        let verified = again.verify_contact_for_tab(&tab, "ben", number).await;
        assert!(verified.is_err());
        // The question shows what both encryption dialogs show: the number
        // from before, and the one that Ben sees now.
        let hooks = Arc::clone(ada_hooks.lock().unwrap().last().unwrap());
        let mut asked = None;
        for _ in 0..500 {
            asked = hooks.trust_store().confirmations().first();
            if asked.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let asked = asked.expect("the user is asked");
        assert_eq!(asked.old_number, *number);
        assert_eq!(asked.new_number, bens.safety_number);
        assert_ne!(asked.old_number, asked.new_number);
        hooks.trust_store().confirmations().shut_down();
        cm.close_now();
        // Trusted on a computer that never saw the old key: compare again.
        let (fresh, tab, cm) = side(0, "-fresh");
        let now = fresh.e2ee_diagnostics_for_tab(&tab, "ben").await.unwrap();
        assert_ne!(now.safety_number, shown.safety_number);
        assert_eq!(
            fresh.contact_verification(&now),
            ContactVerification::Changed
        );
        assert!(
            fresh
                .verify_contact_for_tab(&tab, "ben", number)
                .await
                .is_err()
        );
        cm.close_now();
        ben_cm.close_now();
        let _ = std::fs::remove_dir_all(&base);
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        let byte = |i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
        (0..hex.len()).step_by(2).map(byte).collect()
    }
}
