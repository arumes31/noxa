//! Linked device management, device-link ceremony, idle-device expiry sweeper,
//! and signed device revocation records (port of `internal/server/devices.go`,
//! `device_expiry.go`, and `device_revocations.go`).

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::hmac;
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use noxa_auth::{
    canonical_public_key, load_public_key, source_address_key, unique_id_from_public_key,
    verify_challenge,
};
use noxa_devicetrust::verify_key_claim;
use noxa_gocompat_ed25519::verify as ed25519_verify;
use noxa_netproto::{
    DEVICE_ACTION_ACTIVITY, DEVICE_ACTION_ENDORSE, DEVICE_ACTION_HISTORY_ACK,
    DEVICE_ACTION_HISTORY_GET, DEVICE_ACTION_HISTORY_PUT, DEVICE_ACTION_KEY_CLAIM,
    DEVICE_ACTION_LINK_CANCEL, DEVICE_ACTION_LINK_CLAIM, DEVICE_ACTION_LINK_CREATE,
    DEVICE_ACTION_LINK_DECIDE, DEVICE_ACTION_LINK_STATUS, DEVICE_ACTION_LIST,
    DEVICE_ACTION_PASSKEY_DELETE, DEVICE_ACTION_PASSKEY_LOGIN_BEGIN,
    DEVICE_ACTION_PASSKEY_LOGIN_FINISH, DEVICE_ACTION_PASSKEY_REGISTER_BEGIN,
    DEVICE_ACTION_PASSKEY_REGISTER_FINISH, DEVICE_ACTION_PUSH_CONFIG,
    DEVICE_ACTION_PUSH_PREFERENCES, DEVICE_ACTION_PUSH_SUBSCRIBE, DEVICE_ACTION_PUSH_UNSUBSCRIBE,
    DEVICE_ACTION_READ, DEVICE_ACTION_RENAME, DEVICE_ACTION_REVOKE, DEVICE_ACTION_SIGN_OUT,
    DEVICE_EVENT_EXPIRY_WARNING, DEVICE_EVENT_LINK_CLAIMED, DEVICE_EVENT_LINKED,
    DEVICE_EVENT_RENAMED, DEVICE_EVENT_REVOKED, DEVICE_REVOCATION_REASON_USER, DeviceEvent,
    DeviceInfo, DeviceRequest, DeviceResult, DeviceRevocation, Frame, LINK_STATE_APPROVED,
    LINK_STATE_CLAIMED, LINK_STATE_DENIED, LINK_STATE_EXPIRED, LINK_STATE_PENDING,
    MAX_DEVICE_REVOCATION_SKEW, MAX_LISTED_REVOCATIONS, MSG_DEVICE_EVENT, MSG_DEVICE_RESULT,
    MessageType, decode, device_approval_transcript, device_key_claim_ref,
    device_key_claim_transcript, device_link_binding_transcript, device_revocation_transcript,
    key_fingerprint, link_claim_transcript, link_proof, valid_revocation_fields,
};
use noxa_store::{
    DEVICE_KIND_DESKTOP, DEVICE_KIND_WEB, DEVICE_REVOKED_BY_ADMIN_RESET, DEVICE_REVOKED_BY_USER,
    DEVICE_REVOKED_IDLE, Device, NewDevice, SignedRevocation,
};
use serde::Serialize;
use subtle::ConstantTimeEq;
use time::OffsetDateTime;
use zeroize::Zeroizing;

use crate::deps::BackendError;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_NOT_AUTHENTICATED, ERR_CODE_NOT_FOUND,
    ERR_CODE_PERMISSION_DENIED, ERR_CODE_UNAVAILABLE, ROLE_WRITE_CEILING, TcpServer,
};
use crate::passkeys::passkey_infos;

/// Bounds an unclaimed device link and, after a claim, the time left for the
/// decision and for the claiming device to sign in.
pub const DEVICE_LINK_TTL: Duration = Duration::from_secs(120);

/// Ends a pending device link after this many wrong HMAC proofs.
pub const DEVICE_LINK_MAX_PROOF_FAILURES: usize = 5;

/// Unambiguous 31-symbol alphabet omitting look-alikes (`0/O`, `1/I/L`).
pub const LINK_CODE_ALPHABET: &[u8] = b"23456789ABCDEFGHJKMNPQRSTUVWXYZ";

/// Length of a normalized device link code (`XXXX-XXXX` when formatted).
pub const LINK_CODE_LENGTH: usize = 8;

/// Revokes a linked device unused this long (180 days). The first device of an
/// account never expires.
pub const DEVICE_IDLE_REVOKE: Duration = Duration::from_secs(180 * 24 * 60 * 60);

/// Warns every session of an account 14 days before idle revocation (166 days).
pub const DEVICE_IDLE_WARN: Duration = Duration::from_secs((180 - 14) * 24 * 60 * 60);

/// Frequency of the background idle-device, history, and Olm expiry sweep.
pub const DEVICE_EXPIRY_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How often useless voice and call keys are cleared: 64 of them block their
/// sender's new ones.
const OLM_CONTROL_EXPIRY_INTERVAL: Duration = Duration::from_secs(60);

/// Integration bus event type for device changes (`eventbus.DeviceChangedType`).
pub const EVENTBUS_DEVICE_CHANGED_TYPE: &str = "device.changed";

/// Token-bucket limiter matching Go's `rate.NewLimiter(rate.Every(2*time.Minute), 5)`
/// for per-IP wrong link-code throttling.
#[derive(Debug)]
struct CodeFailureBucket {
    tokens: f64,
    last: Instant,
}

impl CodeFailureBucket {
    const BURST: f64 = 5.0;
    const REFILL_SECS: f64 = 120.0;

    fn new(now: Instant) -> Self {
        Self {
            tokens: Self::BURST,
            last: now,
        }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        if elapsed > 0.0 {
            self.tokens = (self.tokens + elapsed / Self::REFILL_SECS).min(Self::BURST);
            self.last = now;
        }
    }

    fn tokens_at(&mut self, now: Instant) -> f64 {
        self.refill(now);
        self.tokens
    }

    fn consume_one(&mut self, now: Instant) {
        self.refill(now);
        self.tokens = (self.tokens - 1.0).max(0.0);
    }
}

/// One pending "Other login for this server" device link.
#[derive(Clone)]
pub(crate) struct DeviceLink {
    pub id: String,
    pub secret: Zeroizing<Vec<u8>>,
    pub code: String,
    pub principal: String,
    pub user_id: i64,
    pub creator_client_id: String,
    pub creator_device_id: String,
    pub creator_key: String,
    pub expires: SystemTime,
    pub state: String,
    pub proof_failures: usize,
    pub claim_key: String,
    pub claim_x25519: String,
    pub claim_sig: Vec<u8>,
    pub claim_platform: String,
    pub claim_via: String,
    pub binding: String,
    pub binding_sig: Vec<u8>,
}

impl fmt::Debug for DeviceLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceLink")
            .field("id", &self.id)
            .field("secret", &"[REDACTED]")
            .field("code", &"[REDACTED]")
            .field("principal", &self.principal)
            .field("creator_device_id", &self.creator_device_id)
            .field("state", &self.state)
            .field("expires", &self.expires)
            .finish()
    }
}

/// In-memory pending device-link registry (`deviceLinks` in `devices.go`).
pub struct DeviceLinks {
    inner: Mutex<DeviceLinksInner>,
}

struct DeviceLinksInner {
    by_id: HashMap<String, DeviceLink>,
    by_code: HashMap<String, String>,
    code_failures: HashMap<String, CodeFailureBucket>,
}

impl Default for DeviceLinks {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceLinks {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(DeviceLinksInner {
                by_id: HashMap::new(),
                by_code: HashMap::new(),
                code_failures: HashMap::new(),
            }),
        }
    }

    /// Number of currently tracked pending/decided links (for diagnostics/tests).
    #[must_use]
    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .by_id
            .len()
    }

    /// Reports whether no links are tracked.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Sweeps expired links immediately (exposed for deterministic tests).
    pub fn sweep(&self, now: SystemTime) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.sweep(now);
    }
}

impl DeviceLinksInner {
    fn sweep(&mut self, now: SystemTime) {
        let mut drop_ids = Vec::new();
        for (id, link) in &self.by_id {
            let grace = if link.state == LINK_STATE_APPROVED || link.state == LINK_STATE_DENIED {
                link.expires + DEVICE_LINK_TTL
            } else {
                link.expires
            };
            if now > grace {
                drop_ids.push((id.clone(), link.code.clone()));
            }
        }
        for (id, code) in drop_ids {
            self.by_id.remove(&id);
            self.by_code.remove(&code);
        }
        if self.code_failures.len() > 4096 {
            self.code_failures.clear();
        }
    }

    fn code_limiter(&mut self, ip_key: &str, now: Instant) -> &mut CodeFailureBucket {
        self.code_failures
            .entry(ip_key.to_owned())
            .or_insert_with(|| CodeFailureBucket::new(now))
    }
}

/// Maps a linked device ID to its live sessions for O(sessions-of-device)
/// Olm doorbell delivery (`deviceSessionIndex` in `devices.go`).
#[derive(Default)]
pub struct DeviceSessionIndex {
    sessions: Mutex<HashMap<String, HashMap<String, Weak<Client>>>>,
}

impl DeviceSessionIndex {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn move_client(&self, client: &Arc<Client>, from: &str, to: &str) {
        let cid = client.id();
        self.move_client_with_id(client, &cid, from, to);
    }

    /// Updates the index without re-acquiring `client.state` (called while
    /// holding `client.state` write lock, enforcing lock order
    /// `client.state -> device_sessions.sessions`).
    pub fn move_client_with_id(&self, client: &Arc<Client>, cid: &str, from: &str, to: &str) {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if !from.is_empty()
            && let Some(set) = map.get_mut(from)
        {
            set.remove(cid);
            if set.is_empty() {
                map.remove(from);
            }
        }
        if !to.is_empty() {
            map.entry(to.to_owned())
                .or_default()
                .insert(cid.to_owned(), Arc::downgrade(client));
        }
    }

    pub fn remove_client_id(&self, device_id: &str, client_id: &str) {
        if device_id.is_empty() {
            return;
        }
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = map.get_mut(device_id) {
            set.remove(client_id);
            if set.is_empty() {
                map.remove(device_id);
            }
        }
    }

    #[must_use]
    pub fn of(&self, device_id: &str) -> Vec<Arc<Client>> {
        let mut map = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
        let Some(set) = map.get_mut(device_id) else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(set.len());
        set.retain(|_, weak| match weak.upgrade() {
            Some(c) => {
                out.push(c);
                true
            }
            None => false,
        });
        if set.is_empty() {
            map.remove(device_id);
        }
        out
    }
}

/// Accepts canonical standard base64 of a non-zero 32-byte X25519 public key.
#[must_use]
pub fn valid_device_x25519(key: &str) -> bool {
    let Ok(raw) = STANDARD.decode(key) else {
        return false;
    };
    raw.len() == 32 && STANDARD.encode(&raw) == key && raw.iter().any(|&b| b != 0)
}

/// Uppercases a typed link code and drops `-` and space separators.
#[must_use]
pub fn normalize_link_code(code: &str) -> String {
    code.to_uppercase()
        .chars()
        .filter(|&c| c != '-' && c != ' ')
        .collect()
}

/// Groups an 8-character code as `XXXX-XXXX` for display.
#[must_use]
pub fn format_link_code(code: &str) -> String {
    if !code.is_ascii() || code.len() != LINK_CODE_LENGTH {
        return code.to_owned();
    }
    format!("{}-{}", &code[..4], &code[4..])
}

fn random_link_code() -> Result<String, getrandom::Error> {
    let mut buf = [0u8; LINK_CODE_LENGTH];
    getrandom::fill(&mut buf)?;
    let mut out = String::with_capacity(LINK_CODE_LENGTH);
    for b in buf {
        out.push(LINK_CODE_ALPHABET[usize::from(b) % LINK_CODE_ALPHABET.len()] as char);
    }
    Ok(out)
}

/// Projects a `noxa_store::Device` into wire `noxa_netproto::DeviceInfo`.
#[must_use]
pub fn device_info(d: &Device, current_device_id: &str) -> DeviceInfo {
    DeviceInfo {
        device_id: d.device_id.clone(),
        passkey_proof: (!d.passkey_proof.is_empty()).then(|| d.passkey_proof.clone()),
        kind: d.kind.clone(),
        name: d.name.clone(),
        fingerprint: key_fingerprint(&d.ed25519_public),
        x25519_public: d.x25519_public.clone(),
        key_claim: d.key_claim.clone(),
        first_device: d.first_device,
        ed25519_public: d.ed25519_public.clone(),
        confirmed: d.first_device || !d.approval_signature.is_empty(),
        approved_by: d.approved_by.clone(),
        current: !current_device_id.is_empty() && d.device_id == current_device_id,
        created_at: d.created_at.unix_timestamp(),
        last_seen_at: d.last_seen_at.unix_timestamp(),
        expiry_warned_at: d.expiry_warned_at.map_or(0, OffsetDateTime::unix_timestamp),
        revoked_at: d.revoked_at.map_or(0, OffsetDateTime::unix_timestamp),
    }
}

/// Verifies a signed device revocation request (`verifyRevocationSignature` in
/// `device_revocations.go`).
pub fn verify_revocation_signature(
    principal: &str,
    signer: &Device,
    target: &Device,
    signed_at: i64,
    signature: &[u8],
    now: SystemTime,
) -> Result<(), &'static str> {
    if signer.device_id.is_empty()
        || !signer.active()
        || (!signer.first_device && signer.approval_signature.is_empty())
    {
        return Err("invalid device revocation signature");
    }
    if target.ed25519_public.is_empty() || signature.len() != 64 {
        return Err("invalid device revocation signature");
    }
    let now_secs = now
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_secs() as i64;
    let skew = MAX_DEVICE_REVOCATION_SKEW.as_secs() as i64;
    if signed_at <= 0 || signed_at < now_secs - skew || signed_at > now_secs + skew {
        return Err("invalid device revocation signature");
    }
    let key = load_public_key(&signer.ed25519_public)
        .map_err(|_| "invalid device revocation signature")?;
    let rev = DeviceRevocation {
        device_id: target.device_id.clone(),
        ed25519_public: target.ed25519_public.clone(),
        x25519_public: target.x25519_public.clone(),
        revoked_at: 0,
        reason: DEVICE_REVOCATION_REASON_USER.to_string(),
        signer_device_id: signer.device_id.clone(),
        signed_at,
        signature: signature.to_vec(),
    };
    if !valid_revocation_fields(&rev) {
        return Err("invalid device revocation signature");
    }
    let transcript = device_revocation_transcript(
        principal,
        &signer.device_id,
        &target.device_id,
        &target.ed25519_public,
        &target.x25519_public,
        signed_at,
        DEVICE_REVOCATION_REASON_USER,
    );
    if !ed25519_verify(&key, &transcript, signature) {
        return Err("invalid device revocation signature");
    }
    Ok(())
}

#[derive(Serialize)]
struct DeviceChangeEvent<'a> {
    action: &'a str,
    unique_id: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    reason: &'a str,
    device: DeviceChangeInfo,
}

#[derive(Serialize)]
struct DeviceChangeInfo {
    device_id: String,
    kind: String,
    name: String,
    fingerprint: String,
    #[serde(skip_serializing_if = "is_false")]
    confirmed: bool,
    #[serde(skip_serializing_if = "is_false")]
    first_device: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    approved_by: String,
    created_at: i64,
    last_seen_at: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    expiry_warned_at: i64,
    #[serde(skip_serializing_if = "is_zero_i64")]
    revoked_at: i64,
}

fn is_false(v: &bool) -> bool {
    !*v
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}

impl TcpServer {
    /// Returns all currently authenticated sessions of `principal`.
    #[must_use]
    pub fn sessions_of(&self, principal: &str) -> Vec<Arc<Client>> {
        self.all_clients()
            .into_iter()
            .filter(|c| c.is_authed() && c.unique_id() == principal)
            .collect()
    }

    /// Returns all client IDs of currently authenticated sessions of `principal`.
    #[must_use]
    pub fn session_ids_by_unique_id(&self, principal: &str) -> Vec<String> {
        self.sessions_of(principal)
            .into_iter()
            .map(|c| c.id())
            .collect()
    }

    /// Resolves a linked device Ed25519 key to `(principal, user_id)` using
    /// `deps.devices` (or `Ok(None)` if unknown/unproven, `Err(DeviceRevoked)` if revoked).
    pub async fn device_login_principal_from_store(
        &self,
        public_key: &str,
    ) -> Result<Option<(String, i64)>, BackendError> {
        let Some(devices) = self.deps.devices.as_ref() else {
            return Ok(None);
        };
        let d = match devices.device_by_key(public_key).await {
            Ok(d) => d,
            Err(BackendError::DeviceNotFound) => return Ok(None),
            Err(err) => return Err(err),
        };
        if d.key_unproven {
            return Ok(None);
        }
        if !d.active() {
            return Err(BackendError::DeviceRevoked);
        }
        Ok(Some((d.principal, d.user_id)))
    }

    /// Refuses sessions whose signing key belongs to a revoked device of `principal`.
    pub async fn session_device_rejection_from_store(
        &self,
        client: &Client,
        principal: &str,
    ) -> Result<Option<String>, BackendError> {
        let key = client.device_session_key();
        if key.is_empty() {
            return Ok(None);
        }
        let Some(devices) = self.deps.devices.as_ref() else {
            return Ok(None);
        };
        let d = match devices.device_by_key(&key).await {
            Ok(d) => d,
            Err(BackendError::DeviceNotFound) => return Ok(None),
            Err(err) => return Err(err),
        };
        if !d.active() && d.principal == principal {
            return Ok(Some(
                "this device was signed out; link it again".to_string(),
            ));
        }
        Ok(None)
    }

    /// Attaches the linked device ID to `client` after session publication,
    /// re-verifying activity so concurrent revocations cannot slip past.
    pub async fn attach_session_device_from_store(
        &self,
        client: &Arc<Client>,
        principal: &str,
    ) -> String {
        let key = client.device_session_key();
        if key.is_empty() || !client.key_proven() {
            return String::new();
        }
        let Some(devices) = self.deps.devices.as_ref() else {
            return String::new();
        };
        let mut d = match devices.device_by_key(&key).await {
            Ok(d) => d,
            Err(BackendError::DeviceNotFound) => return String::new(),
            Err(err) => {
                tracing::warn!(
                    client_id = %client.id(),
                    error = %err,
                    "device lookup for new session failed"
                );
                client.revoke_session();
                client.close_connection();
                return String::new();
            }
        };
        if d.principal != principal {
            return String::new();
        }
        self.set_client_device_id(client, &d.device_id);
        if d.active() {
            match devices.device_by_key(&key).await {
                Ok(refreshed) => d = refreshed,
                Err(_) => {
                    client.revoke_session();
                    client.close_connection();
                    return String::new();
                }
            }
        }
        if !d.active() {
            client.revoke_session();
            client.close_connection();
            return String::new();
        }
        if let Err(err) = devices
            .touch_device(&d.device_id, OffsetDateTime::now_utc())
            .await
        {
            tracing::warn!(error = %err, "recording device activity failed");
        }
        if d.key_unproven
            && let Err(err) = devices.mark_device_key_proven(&d.device_id).await
        {
            tracing::warn!(error = %err, "recording proven device key failed");
        }
        d.device_id
    }

    /// Updates `client`'s device ID and keeps `device_sessions` index synchronized
    /// under `client.state` write lock (`client.state -> device_sessions`).
    pub fn set_client_device_id(&self, client: &Arc<Client>, device_id: &str) {
        client.set_device_id_indexed(device_id, &self.device_sessions);
    }

    /// Registers a desktop session's identity key (or self-rooted web guest key)
    /// as its first device when it first manages devices.
    pub async fn ensure_desktop_device(
        &self,
        client: &Arc<Client>,
    ) -> Result<Device, BackendError> {
        let Some(devices) = self.deps.devices.as_ref() else {
            return Err(BackendError::Unavailable(
                "device management is unavailable".into(),
            ));
        };
        let current = client.current_device_id();
        if !current.is_empty() {
            return devices.device_by_id(&client.unique_id(), &current).await;
        }
        let key = client.device_session_key();
        if key.is_empty() || !client.key_proven() {
            return Err(BackendError::DeviceNotFound);
        }
        let (kind, name) = if client.is_web_transport() {
            let derived =
                unique_id_from_public_key(&key).map_err(|_| BackendError::DeviceNotFound)?;
            if derived != client.unique_id() || client.user_id() > 0 {
                return Err(BackendError::DeviceNotFound);
            }
            (DEVICE_KIND_WEB, "Browser")
        } else {
            (DEVICE_KIND_DESKTOP, "Desktop")
        };
        let limit = self
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .web
            .device_limit();
        let d = devices
            .add_device(
                NewDevice {
                    principal: client.unique_id(),
                    user_id: client.user_id(),
                    kind: kind.to_string(),
                    name: name.to_string(),
                    ed25519_public: key,
                    x25519_public: client.x25519(),
                    ..Default::default()
                },
                limit,
            )
            .await?;
        self.set_client_device_id(client, &d.device_id);
        Ok(d)
    }

    /// Main dispatcher for `MsgDeviceRequest` (`handleDeviceRequest` in `devices.go`).
    pub async fn handle_device_request(
        &self,
        client: &Arc<Client>,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let req = match decode::<DeviceRequest>(Some(frame)) {
            Ok(r) if r.valid() => r,
            _ => {
                return self
                    .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid device request")
                    .await;
            }
        };
        let Some(devices) = self.deps.devices.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };

        if !client.is_authed() {
            return match req.action.as_str() {
                DEVICE_ACTION_LINK_CLAIM => {
                    self.handle_link_claim_checked(client, origin, req).await
                }
                DEVICE_ACTION_LINK_STATUS => self.handle_link_status(client, req).await,
                DEVICE_ACTION_PASSKEY_LOGIN_BEGIN | DEVICE_ACTION_PASSKEY_LOGIN_FINISH => {
                    self.handle_passkey_request(client, origin, req).await
                }
                _ => {
                    self.send_error_for(
                        client,
                        origin,
                        ERR_CODE_NOT_AUTHENTICATED,
                        "not authenticated",
                    )
                    .await
                }
            };
        }

        let principal = client.unique_id();
        if principal.starts_with("guest:") {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "sign in with an identity to manage devices",
                )
                .await;
        }

        match req.action.as_str() {
            DEVICE_ACTION_ENDORSE => self.handle_endorse(client, origin, req).await,
            DEVICE_ACTION_KEY_CLAIM => self.handle_key_claim(client, origin, req).await,
            DEVICE_ACTION_HISTORY_PUT | DEVICE_ACTION_HISTORY_GET | DEVICE_ACTION_HISTORY_ACK => {
                self.handle_history(client, origin, req).await
            }
            DEVICE_ACTION_PUSH_CONFIG
            | DEVICE_ACTION_PUSH_SUBSCRIBE
            | DEVICE_ACTION_PUSH_UNSUBSCRIBE
            | DEVICE_ACTION_PUSH_PREFERENCES
            | DEVICE_ACTION_ACTIVITY
            | DEVICE_ACTION_READ => self.handle_push_request(client, origin, req).await,
            DEVICE_ACTION_PASSKEY_REGISTER_BEGIN
            | DEVICE_ACTION_PASSKEY_REGISTER_FINISH
            | DEVICE_ACTION_PASSKEY_DELETE => {
                self.handle_passkey_request(client, origin, req).await
            }
            DEVICE_ACTION_PASSKEY_LOGIN_BEGIN | DEVICE_ACTION_PASSKEY_LOGIN_FINISH => {
                self.send_error_for(client, origin, ERR_CODE_MALFORMED, "already authenticated")
                    .await
            }
            DEVICE_ACTION_LIST => {
                if let Err(err) = self.ensure_desktop_device(client).await
                    && !matches!(
                        err,
                        BackendError::DeviceNotFound | BackendError::DeviceLimit
                    )
                {
                    return self.device_failure(client, origin, &err).await;
                }
                let list = match devices.list_devices(&principal, false).await {
                    Ok(v) => v,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                let current = client.current_device_id();
                let mut out = DeviceResult {
                    action: req.action,
                    devices: list.iter().map(|d| device_info(d, &current)).collect(),
                    ..Default::default()
                };
                if let Some(pk_store) = self.deps.passkeys.as_ref() {
                    match pk_store.passkeys(&principal).await {
                        Ok(rows) => out.passkeys = passkey_infos(&rows),
                        Err(err) => return self.device_failure(client, origin, &err).await,
                    }
                }
                self.write_message(client, MSG_DEVICE_RESULT, &out).await
            }
            DEVICE_ACTION_RENAME => {
                let d = match devices
                    .rename_device(&principal, &req.device_id, &req.name)
                    .await
                {
                    Ok(d) => d,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                let mut info = device_info(&d, "");
                self.notify_devices(
                    &principal,
                    DeviceEvent {
                        event: DEVICE_EVENT_RENAMED.to_string(),
                        device: Some(info.clone()),
                        ..Default::default()
                    },
                );
                info.current = d.device_id == client.current_device_id();
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        device: Some(info),
                        ..Default::default()
                    },
                )
                .await
            }
            DEVICE_ACTION_SIGN_OUT => {
                let device_id = client.current_device_id();
                if device_id.is_empty() {
                    return self
                        .device_failure(client, origin, &BackendError::DeviceNotFound)
                        .await;
                }
                let d = match devices.sign_out_device(&principal, &device_id).await {
                    Ok(d) => d,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                let write_res = self
                    .write_message(
                        client,
                        MSG_DEVICE_RESULT,
                        &DeviceResult {
                            action: req.action,
                            ..Default::default()
                        },
                    )
                    .await;
                self.after_devices_revoked(&principal, &[d], DEVICE_REVOKED_BY_USER, &principal)
                    .await;
                write_res
            }
            DEVICE_ACTION_REVOKE => {
                let target = match devices.device_by_id(&principal, &req.device_id).await {
                    Ok(d) => d,
                    Err(err) => return self.device_failure(client, origin, &err).await,
                };
                if target.first_device && target.device_id != client.current_device_id() {
                    return self
                        .send_error_for(
                            client,
                            origin,
                            ERR_CODE_PERMISSION_DENIED,
                            "the first device cannot be signed out from another device",
                        )
                        .await;
                }
                let d = if !req.signature.is_empty() {
                    let signer = devices
                        .device_by_id(&principal, &client.current_device_id())
                        .await;
                    let Ok(signer) = signer else {
                        return self
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                "the device revocation signature is invalid",
                            )
                            .await;
                    };
                    if verify_revocation_signature(
                        &principal,
                        &signer,
                        &target,
                        req.revoked_at,
                        &req.signature,
                        SystemTime::now(),
                    )
                    .is_err()
                    {
                        return self
                            .send_error_for(
                                client,
                                origin,
                                ERR_CODE_PERMISSION_DENIED,
                                "the device revocation signature is invalid",
                            )
                            .await;
                    }
                    match self
                        .revoke_device_signed(
                            &principal,
                            &req.device_id,
                            &SignedRevocation {
                                signer_device_id: signer.device_id,
                                signed_at: req.revoked_at,
                                signature: req.signature,
                            },
                            &principal,
                        )
                        .await
                    {
                        Ok(d) => d,
                        Err(err) => return self.device_failure(client, origin, &err).await,
                    }
                } else {
                    match self
                        .revoke_device(
                            &principal,
                            &req.device_id,
                            DEVICE_REVOKED_BY_USER,
                            &principal,
                        )
                        .await
                    {
                        Ok(d) => d,
                        Err(err) => return self.device_failure(client, origin, &err).await,
                    }
                };
                let info = device_info(&d, "");
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        device: Some(info),
                        ..Default::default()
                    },
                )
                .await
            }
            DEVICE_ACTION_LINK_CREATE => self.handle_link_create(client, origin).await,
            DEVICE_ACTION_LINK_CANCEL => {
                {
                    let mut links = self.links.inner.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(link) = links.by_id.get(&req.link_id)
                        && link.creator_client_id == client.id()
                    {
                        let code = link.code.clone();
                        links.by_id.remove(&req.link_id);
                        links.by_code.remove(&code);
                    }
                }
                self.write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        link_id: req.link_id,
                        ..Default::default()
                    },
                )
                .await
            }
            DEVICE_ACTION_LINK_DECIDE => self.handle_link_decide(client, origin, req).await,
            _ => {
                self.send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid device request")
                    .await
            }
        }
    }

    async fn handle_key_claim(
        &self,
        client: &Arc<Client>,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let mut d = match self.ensure_desktop_device(client).await {
            Ok(d) => d,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let principal = client.unique_id();
        if !verify_key_claim(
            &device_key_claim_ref(&principal),
            &d.ed25519_public,
            &d.x25519_public,
            &req.signature,
        ) {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "the key claim does not match this device's keys",
                )
                .await;
        }
        if d.key_claim != req.signature
            && let Some(devices) = self.deps.devices.as_ref()
        {
            match devices
                .set_device_key_claim(&principal, &d.device_id, &req.signature)
                .await
            {
                Ok(updated) => d = updated,
                Err(err) => return self.device_failure(client, origin, &err).await,
            }
        }
        let info = device_info(&d, &client.current_device_id());
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: req.action,
                device: Some(info),
                ..Default::default()
            },
        )
        .await
    }

    pub(crate) async fn device_failure(
        &self,
        client: &Client,
        origin: MessageType,
        err: &BackendError,
    ) -> Result<(), DispatchError> {
        match err {
            BackendError::DeviceNotFound => {
                self.send_error_for(client, origin, ERR_CODE_NOT_FOUND, "device not found")
                    .await
            }
            BackendError::DeviceLimit => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "this account has the maximum number of devices; remove one under Devices & passkeys",
                )
                .await
            }
            BackendError::DeviceKeyInUse => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "this device key is already registered",
                )
                .await
            }
            BackendError::PasskeyNotFound => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "the passkey was removed",
                )
                .await
            }
            _ => {
                tracing::warn!(client_id = %client.id(), error = %err, "device request failed");
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device request failed",
                )
                .await
            }
        }
    }

    /// Revokes a device, closes all its live sessions, notifies sibling
    /// sessions, publishes an integration event, and writes an audit record.
    pub async fn revoke_device(
        &self,
        principal: &str,
        device_id: &str,
        reason: &str,
        actor: &str,
    ) -> Result<Device, BackendError> {
        let Some(devices) = self.deps.devices.as_ref() else {
            return Err(BackendError::Unavailable(
                "device management is unavailable".into(),
            ));
        };
        let d = devices.revoke_device(principal, device_id, reason).await?;
        self.after_devices_revoked(principal, std::slice::from_ref(&d), reason, actor)
            .await;
        Ok(d)
    }

    /// Revokes a device with a verified signed revocation record.
    pub async fn revoke_device_signed(
        &self,
        principal: &str,
        device_id: &str,
        sig: &SignedRevocation,
        actor: &str,
    ) -> Result<Device, BackendError> {
        let Some(devices) = self.deps.devices.as_ref() else {
            return Err(BackendError::Unavailable(
                "device management is unavailable".into(),
            ));
        };
        if !devices.supports_signed_revocations() {
            return self
                .revoke_device(principal, device_id, DEVICE_REVOKED_BY_USER, actor)
                .await;
        }
        let d = devices
            .revoke_device_signed(principal, device_id, sig)
            .await?;
        self.after_devices_revoked(
            principal,
            std::slice::from_ref(&d),
            DEVICE_REVOKED_BY_USER,
            actor,
        )
        .await;
        Ok(d)
    }

    /// Revokes every device of `principal` except `keep` (admin / integration reset).
    pub async fn reset_devices(
        &self,
        principal: &str,
        keep: &str,
        actor: &str,
    ) -> Result<Vec<Device>, BackendError> {
        let Some(devices) = self.deps.devices.as_ref() else {
            return Err(BackendError::Unavailable(
                "device management is unavailable".into(),
            ));
        };
        let revoked = devices
            .reset_devices(principal, keep, DEVICE_REVOKED_BY_ADMIN_RESET)
            .await?;
        self.after_devices_revoked(principal, &revoked, DEVICE_REVOKED_BY_ADMIN_RESET, actor)
            .await;
        Ok(revoked)
    }

    /// Post-revocation fanout: notifies sibling devices, publishes integration
    /// events, closes every live session of revoked devices, and audits.
    pub async fn after_devices_revoked(
        &self,
        principal: &str,
        revoked: &[Device],
        reason: &str,
        actor: &str,
    ) {
        if revoked.is_empty() {
            return;
        }
        let mut ids = HashSet::with_capacity(revoked.len());
        let mut revoked_keys = HashSet::with_capacity(revoked.len());
        for d in revoked {
            ids.insert(d.device_id.as_str());
            if !d.ed25519_public.is_empty() {
                revoked_keys.insert(d.ed25519_public.as_str());
            }
            let info = device_info(d, "");
            self.notify_devices(
                principal,
                DeviceEvent {
                    event: DEVICE_EVENT_REVOKED.to_string(),
                    device: Some(info.clone()),
                    reason: reason.to_string(),
                    ..Default::default()
                },
            );
            self.publish_device_change("revoked", principal, reason, info);
        }
        for c in self.sessions_of(principal) {
            if ids.contains(c.current_device_id().as_str()) {
                c.revoke_session();
                self.resume.revoke(&c);
                c.close_connection();
            }
        }
        // Evict any parked (or live) resume entries bound to the revoked devices.
        self.resume.revoke_devices(principal, &ids, &revoked_keys);
        for d in revoked {
            let detail = format!("device={} name={} reason={}", d.device_id, d.name, reason);
            self.audit(actor, "device_revoke", principal, &detail).await;
        }
    }

    /// Lists recent device revocations of `principal` for the key directory
    /// (`dmRevocations` in `device_revocations.go`).
    pub async fn dm_revocations(
        &self,
        principal: &str,
    ) -> Result<Vec<DeviceRevocation>, BackendError> {
        if principal.is_empty() {
            return Ok(Vec::new());
        }
        let Some(devices) = self.deps.devices.as_ref() else {
            return Ok(Vec::new());
        };
        if !devices.supports_signed_revocations() {
            return Ok(Vec::new());
        }
        let list = devices
            .list_device_revocations(principal, MAX_LISTED_REVOCATIONS as i64)
            .await?;
        let mut out = Vec::with_capacity(list.len());
        for r in list {
            let mut entry = DeviceRevocation {
                device_id: r.device_id,
                ed25519_public: r.ed25519_public,
                x25519_public: r.x25519_public,
                revoked_at: r.revoked_at.unix_timestamp(),
                reason: r.reason,
                ..Default::default()
            };
            if !r.signed.signer_device_id.is_empty() && r.signed.signature.len() == 64 {
                entry.signer_device_id = r.signed.signer_device_id;
                entry.signed_at = r.signed.signed_at;
                entry.signature = r.signed.signature;
            }
            if valid_revocation_fields(&entry) {
                out.push(entry);
            }
        }
        Ok(out)
    }

    /// Publishes a sanitized device change event to the integration bus
    /// (dropping encryption/signing keys and `current`).
    pub(crate) fn publish_device_change(
        &self,
        action: &str,
        principal: &str,
        reason: &str,
        info: DeviceInfo,
    ) {
        let Some(bus) = self.deps.event_bus.as_ref() else {
            return;
        };
        let payload = DeviceChangeEvent {
            action,
            unique_id: principal,
            reason,
            device: DeviceChangeInfo {
                device_id: info.device_id,
                kind: info.kind,
                name: info.name,
                fingerprint: info.fingerprint,
                confirmed: info.confirmed,
                first_device: info.first_device,
                approved_by: info.approved_by,
                created_at: info.created_at,
                last_seen_at: info.last_seen_at,
                expiry_warned_at: info.expiry_warned_at,
                revoked_at: info.revoked_at,
            },
        };
        if let Ok(data) = serde_json::to_vec(&payload) {
            bus.publish_integration_event(EVENTBUS_DEVICE_CHANGED_TYPE, &data);
        }
    }

    /// Dispatches `event` asynchronously to every authenticated session of `principal`.
    pub(crate) fn notify_devices(&self, principal: &str, event: DeviceEvent) {
        for c in self.sessions_of(principal) {
            self.send_device_event_async(c, event.clone(), "device event delivery failed");
        }
    }

    /// Sends one `MsgDeviceEvent` off the caller's task so a slow peer never
    /// stalls the sender or holds server locks.
    pub(crate) fn send_device_event_async(
        &self,
        client: Arc<Client>,
        event: DeviceEvent,
        reason: &'static str,
    ) {
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let Ok(frame) = noxa_netproto::encode(MSG_DEVICE_EVENT, &event) else {
            return;
        };
        handle.spawn(async move {
            let deadline = Instant::now() + ROLE_WRITE_CEILING;
            let Some(_guard) = client.wmu.lock_timeout(ROLE_WRITE_CEILING).await else {
                tracing::debug!(client_id = %client.id(), "{reason}: write lock timed out");
                return;
            };
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return;
            }
            if let Err(err) = client.write_frame_with_timeout(&frame, remaining).await {
                tracing::debug!(client_id = %client.id(), error = %err, "{reason}");
            }
        });
    }

    async fn handle_link_create(
        &self,
        client: &Arc<Client>,
        origin: MessageType,
    ) -> Result<(), DispatchError> {
        let (web_enabled, public_origin, device_limit) = {
            let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
            (
                cfg.web.enabled,
                cfg.web.public_origin(),
                cfg.web.device_limit(),
            )
        };
        let Ok(public_origin) = public_origin else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "this server has not enabled the mobile web app",
                )
                .await;
        };
        if !web_enabled {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "this server has not enabled the mobile web app",
                )
                .await;
        }
        let creator = match self.ensure_desktop_device(client).await {
            Ok(d) => d,
            Err(BackendError::DeviceNotFound) => {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "only a linked device can link another device",
                    )
                    .await;
            }
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let Some(devices) = self.deps.devices.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };
        let active = match devices.list_devices(&client.unique_id(), false).await {
            Ok(v) => v,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        if (active.len() as i64) >= device_limit {
            return self
                .device_failure(client, origin, &BackendError::DeviceLimit)
                .await;
        }
        let mut secret = Zeroizing::new(vec![0u8; 32]);
        let mut id_bytes = [0u8; 16];
        if getrandom::fill(secret.as_mut()).is_err() || getrandom::fill(&mut id_bytes).is_err() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device request failed",
                )
                .await;
        }
        let link_id = URL_SAFE_NO_PAD.encode(id_bytes);
        let now = SystemTime::now();
        let expires = now + DEVICE_LINK_TTL;

        let code = {
            let mut links = self.links.inner.lock().unwrap_or_else(|e| e.into_inner());
            links.sweep(now);
            let stale: Vec<(String, String)> = links
                .by_id
                .iter()
                .filter(|(_, existing)| {
                    existing.creator_device_id == creator.device_id
                        && existing.state == LINK_STATE_PENDING
                })
                .map(|(id, existing)| (id.clone(), existing.code.clone()))
                .collect();
            for (id, old_code) in stale {
                links.by_id.remove(&id);
                links.by_code.remove(&old_code);
            }
            let code_res = loop {
                match random_link_code() {
                    Ok(candidate) if !links.by_code.contains_key(&candidate) => {
                        break Ok(candidate);
                    }
                    Ok(_) => continue,
                    Err(err) => break Err(err),
                }
            };
            if let Ok(ref code) = code_res {
                links.by_code.insert(code.clone(), link_id.clone());
                links.by_id.insert(
                    link_id.clone(),
                    DeviceLink {
                        id: link_id.clone(),
                        secret: secret.clone(),
                        code: code.clone(),
                        principal: client.unique_id(),
                        user_id: client.user_id(),
                        creator_client_id: client.id(),
                        creator_device_id: creator.device_id.clone(),
                        creator_key: creator.ed25519_public.clone(),
                        expires,
                        state: LINK_STATE_PENDING.to_string(),
                        proof_failures: 0,
                        claim_key: String::new(),
                        claim_x25519: String::new(),
                        claim_sig: Vec::new(),
                        claim_platform: String::new(),
                        claim_via: String::new(),
                        binding: String::new(),
                        binding_sig: Vec::new(),
                    },
                );
            }
            code_res
        };
        let Ok(code) = code else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device request failed",
                )
                .await;
        };

        let secret_b64 = URL_SAFE_NO_PAD.encode(&*secret);
        let url = format!("{public_origin}/link#id={link_id}&k={secret_b64}");
        let expires_at = expires
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs() as i64;
        self.audit(
            &client.unique_id(),
            "device_link_create",
            &client.unique_id(),
            &format!("device={}", creator.device_id),
        )
        .await;
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: DEVICE_ACTION_LINK_CREATE.to_string(),
                link_id,
                secret: secret.to_vec(),
                code: format_link_code(&code),
                url,
                expires_at,
                state: LINK_STATE_PENDING.to_string(),
                ..Default::default()
            },
        )
        .await
    }

    async fn handle_link_claim(
        &self,
        client: &Client,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let Some(devices) = self.deps.devices.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };
        let canonical = canonical_public_key(&req.ed25519_public_key);
        if canonical.as_deref() != Ok(req.ed25519_public_key.as_str()) {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid device key")
                .await;
        }
        if !valid_device_x25519(&req.x25519_public_key) {
            return self
                .send_error_for(client, origin, ERR_CODE_MALFORMED, "invalid encryption key")
                .await;
        }
        let claim_ref = if !req.code.is_empty() {
            format!("code:{}", normalize_link_code(&req.code))
        } else {
            format!("link:{}", req.link_id)
        };
        let claim_transcript = device_key_claim_transcript(
            &claim_ref,
            &req.ed25519_public_key,
            &req.x25519_public_key,
        );
        if verify_challenge(&req.ed25519_public_key, &claim_transcript, &req.signature).is_err() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "the device did not prove its key",
                )
                .await;
        }
        match devices.device_by_key(&req.ed25519_public_key).await {
            Ok(_) => {
                self.metrics_sink().inc_auth_failure("tcp", "device_link");
                return self
                    .write_message(
                        client,
                        MSG_DEVICE_RESULT,
                        &DeviceResult {
                            action: req.action,
                            state: LINK_STATE_EXPIRED.to_string(),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            Err(BackendError::DeviceNotFound) => {}
            Err(err) => return self.device_failure(client, origin, &err).await,
        }

        let ip = client.remote_ip();
        let now = SystemTime::now();
        let now_mono = Instant::now();
        let claim_outcome = {
            let mut links = self.links.inner.lock().unwrap_or_else(|e| e.into_inner());
            links.sweep(now);
            let via;
            let link_id_opt = if !req.code.is_empty() {
                via = "code";
                let source = source_address_key(&ip);
                let tokens = links.code_limiter(&source, now_mono).tokens_at(now_mono);
                if tokens < 1.0 {
                    return Err(DispatchError::Protocol("code_rate_limited".into()));
                }
                let norm = normalize_link_code(&req.code);
                let found = links.by_code.get(&norm).cloned();
                if found.is_none() {
                    links.code_limiter(&source, now_mono).consume_one(now_mono);
                }
                found
            } else {
                via = "qr";
                Some(req.link_id.clone())
            };

            let mut claimed_result = None;
            if let Some(id) = link_id_opt
                && let Some(link) = links.by_id.get_mut(&id)
            {
                let mut valid_proof = true;
                if via == "qr" {
                    let tr = link_claim_transcript(
                        &link.id,
                        &req.ed25519_public_key,
                        &req.x25519_public_key,
                    );
                    let expected = link_proof(&link.secret, &tr);
                    let matched: bool = req.proof.as_slice().ct_eq(&expected).into();
                    if !matched {
                        link.proof_failures += 1;
                        valid_proof = false;
                        if link.proof_failures >= DEVICE_LINK_MAX_PROOF_FAILURES {
                            let code = link.code.clone();
                            let lid = link.id.clone();
                            links.by_id.remove(&lid);
                            links.by_code.remove(&code);
                        }
                    }
                }
                if valid_proof
                    && let Some(link) = links.by_id.get_mut(&id)
                    && link.state == LINK_STATE_PENDING
                    && now <= link.expires
                {
                    link.state = LINK_STATE_CLAIMED.to_string();
                    link.claim_key = req.ed25519_public_key.clone();
                    link.claim_x25519 = req.x25519_public_key.clone();
                    link.claim_sig = req.signature.clone();
                    link.claim_platform = req.platform.trim().to_string();
                    link.claim_via = via.to_string();
                    link.expires = now + DEVICE_LINK_TTL;
                    let code_to_remove = link.code.clone();
                    let event = DeviceEvent {
                        event: DEVICE_EVENT_LINK_CLAIMED.to_string(),
                        link_id: link.id.clone(),
                        platform: link.claim_platform.clone(),
                        ed25519_public_key: link.claim_key.clone(),
                        x25519_public_key: link.claim_x25519.clone(),
                        key_claim: link.claim_sig.clone(),
                        via: via.to_string(),
                        ..Default::default()
                    };
                    let info = (
                        link.creator_client_id.clone(),
                        link.creator_key.clone(),
                        link.expires,
                        link.id.clone(),
                        event,
                    );
                    links.by_code.remove(&code_to_remove);
                    claimed_result = Some(info);
                }
            }
            claimed_result
        };

        let Some((creator_client_id, creator_key, expires, link_id, event)) = claim_outcome else {
            self.metrics_sink().inc_auth_failure("tcp", "device_link");
            return self
                .write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        state: LINK_STATE_EXPIRED.to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };

        if let Some(creator) = self.client_by_id(&creator_client_id)
            && let Err(err) = self.write_message(&creator, MSG_DEVICE_EVENT, &event).await
        {
            tracing::debug!(error = %err, "link claim delivery failed");
        }
        let expires_at = expires
            .duration_since(UNIX_EPOCH)
            .unwrap_or(Duration::ZERO)
            .as_secs() as i64;
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: req.action,
                link_id,
                state: LINK_STATE_CLAIMED.to_string(),
                expires_at,
                approver_fingerprint: key_fingerprint(&creator_key),
                ..Default::default()
            },
        )
        .await
    }

    /// Rate-limit-aware wrapper for `handle_link_claim` returning the proper
    /// `ERR_CODE_PERMISSION_DENIED` error frame when too many wrong codes occur.
    async fn handle_link_claim_checked(
        &self,
        client: &Client,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        match self.handle_link_claim(client, origin, req).await {
            Err(DispatchError::Protocol(ref msg)) if msg == "code_rate_limited" => {
                self.send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "too many wrong codes, try again later",
                )
                .await
            }
            other => other,
        }
    }

    async fn handle_link_status(
        &self,
        client: &Client,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let now = SystemTime::now();
        let mut result = DeviceResult {
            action: req.action,
            link_id: req.link_id.clone(),
            state: LINK_STATE_EXPIRED.to_string(),
            ..Default::default()
        };
        {
            let mut links = self.links.inner.lock().unwrap_or_else(|e| e.into_inner());
            links.sweep(now);
            if let Some(link) = links.by_id.get(&req.link_id)
                && link.claim_key == req.ed25519_public_key
            {
                result.state = link.state.clone();
                if link.state == LINK_STATE_APPROVED && !link.binding.is_empty() {
                    result.server_binding = link.binding.clone();
                    result.binding_signature = link.binding_sig.clone();
                    result.approver_device_id = link.creator_device_id.clone();
                    result.approver_key = link.creator_key.clone();
                    result.principal = link.principal.clone();
                }
            }
        }
        self.write_message(client, MSG_DEVICE_RESULT, &result).await
    }

    async fn handle_link_decide(
        &self,
        client: &Arc<Client>,
        origin: MessageType,
        req: DeviceRequest,
    ) -> Result<(), DispatchError> {
        let now = SystemTime::now();
        let claim_opt = {
            let mut links = self.links.inner.lock().unwrap_or_else(|e| e.into_inner());
            links.sweep(now);
            links.by_id.get_mut(&req.link_id).and_then(|link| {
                if link.creator_client_id != client.id() || link.state != LINK_STATE_CLAIMED {
                    return None;
                }
                let snapshot = link.clone();
                if !req.approve {
                    link.state = LINK_STATE_DENIED.to_string();
                }
                Some(snapshot)
            })
        };
        let Some(claim) = claim_opt else {
            return self
                .write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        link_id: req.link_id,
                        state: LINK_STATE_EXPIRED.to_string(),
                        ..Default::default()
                    },
                )
                .await;
        };

        if !req.approve {
            self.audit(
                &client.unique_id(),
                "device_link_deny",
                &client.unique_id(),
                &format!("platform={}", claim.claim_platform),
            )
            .await;
            return self
                .write_message(
                    client,
                    MSG_DEVICE_RESULT,
                    &DeviceResult {
                        action: req.action,
                        link_id: req.link_id,
                        state: LINK_STATE_DENIED.to_string(),
                        ..Default::default()
                    },
                )
                .await;
        }

        let transcript = device_approval_transcript(
            &claim.principal,
            &claim.creator_device_id,
            &claim.claim_key,
            &claim.claim_x25519,
        );
        if verify_challenge(&claim.creator_key, &transcript, &req.signature).is_err() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_PERMISSION_DENIED,
                    "approval signature does not match this device",
                )
                .await;
        }
        if !req.server_binding.is_empty() || !req.binding_signature.is_empty() {
            let bound = device_link_binding_transcript(
                &claim.principal,
                &claim.creator_device_id,
                &claim.claim_key,
                &claim.claim_x25519,
                &req.server_binding,
            );
            if req.server_binding.is_empty()
                || verify_challenge(&claim.creator_key, &bound, &req.binding_signature).is_err()
            {
                return self
                    .send_error_for(
                        client,
                        origin,
                        ERR_CODE_PERMISSION_DENIED,
                        "server binding signature does not match this device",
                    )
                    .await;
            }
        }
        let Some(devices) = self.deps.devices.as_ref() else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "device management is unavailable",
                )
                .await;
        };
        let creator = match devices
            .device_by_id(&claim.principal, &claim.creator_device_id)
            .await
        {
            Ok(c) if c.active() => c,
            Ok(_) => {
                return self
                    .device_failure(client, origin, &BackendError::DeviceNotFound)
                    .await;
            }
            Err(err) => return self.device_failure(client, origin, &err).await,
        };
        let approval = if creator.first_device || !creator.approval_signature.is_empty() {
            req.signature.clone()
        } else {
            Vec::new()
        };
        let name = if claim.claim_platform.is_empty() {
            "Phone".to_string()
        } else {
            claim.claim_platform.clone()
        };
        let limit = self
            .cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .web
            .device_limit();
        let d = match devices
            .add_device(
                NewDevice {
                    principal: claim.principal.clone(),
                    user_id: claim.user_id,
                    kind: DEVICE_KIND_WEB.to_string(),
                    name,
                    ed25519_public: claim.claim_key.clone(),
                    x25519_public: claim.claim_x25519.clone(),
                    approved_by: claim.creator_device_id.clone(),
                    approval_signature: approval,
                    ..Default::default()
                },
                limit,
            )
            .await
        {
            Ok(d) => d,
            Err(err) => return self.device_failure(client, origin, &err).await,
        };

        {
            let mut links = self.links.inner.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(current) = links.by_id.get_mut(&claim.id) {
                current.state = LINK_STATE_APPROVED.to_string();
                current.expires = SystemTime::now() + DEVICE_LINK_TTL;
                current.binding = req.server_binding;
                current.binding_sig = req.binding_signature;
            }
        }

        let info = device_info(&d, "");
        self.notify_devices(
            &claim.principal,
            DeviceEvent {
                event: DEVICE_EVENT_LINKED.to_string(),
                device: Some(info.clone()),
                ..Default::default()
            },
        );
        self.publish_device_change("linked", &claim.principal, "", info.clone());
        self.audit(
            &client.unique_id(),
            "device_link_approve",
            &claim.principal,
            &format!(
                "device={} approved_by={} name={}",
                d.device_id, claim.creator_device_id, d.name
            ),
        )
        .await;
        self.write_message(
            client,
            MSG_DEVICE_RESULT,
            &DeviceResult {
                action: req.action,
                link_id: req.link_id,
                state: LINK_STATE_APPROVED.to_string(),
                device: Some(info),
                ..Default::default()
            },
        )
        .await
    }

    /// Runs the background idle-device, history-copy, and Olm retention sweeper
    /// until `stop_rx` triggers (`MaintainDeviceExpiry` in `device_expiry.go`).
    pub async fn maintain_device_expiry(&self) {
        let mut stop_rx = self.stop_tx.subscribe();
        let mut ticker = tokio::time::interval_at(
            tokio::time::Instant::now() + DEVICE_EXPIRY_INTERVAL,
            DEVICE_EXPIRY_INTERVAL,
        );
        let mut controls = tokio::time::interval_at(
            tokio::time::Instant::now() + OLM_CONTROL_EXPIRY_INTERVAL,
            OLM_CONTROL_EXPIRY_INTERVAL,
        );
        loop {
            self.run_device_expiry_pass(OffsetDateTime::now_utc()).await;
            loop {
                let everything = tokio::select! {
                    _ = stop_rx.wait_for(|&stopped| stopped) => return,
                    _ = ticker.tick() => true,
                    _ = controls.tick() => false,
                };
                if everything {
                    break;
                }
                self.expire_stale_olm_controls().await;
            }
        }
    }

    /// Clears voice and call keys that nobody can use any more.
    async fn expire_stale_olm_controls(&self) {
        let Some(adm) = self.deps.olm_admission.as_ref() else {
            return;
        };
        for _ in 0..100 {
            match tokio::time::timeout(Duration::from_secs(5), adm.expire_pending_olm_controls())
                .await
            {
                Ok(Ok(cleared)) if cleared < 200 => break,
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "Olm pending control sweep failed");
                    break;
                }
                Err(_) => break,
            }
        }
    }

    /// Runs one pass of the idle-device, history-copy, and Olm maintenance sweep.
    pub async fn run_device_expiry_pass(&self, now: OffsetDateTime) {
        self.expire_idle_devices(now).await;
        self.expire_history_copies(now).await;
        if let Some((olm_dir, _)) = self.olm_directory() {
            if let Some(adm) = self.deps.olm_admission.as_ref() {
                for _ in 0..100 {
                    match tokio::time::timeout(Duration::from_secs(5), adm.expire_olm_attempts())
                        .await
                    {
                        Ok(Ok(expired)) if expired < 200 => break,
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => {
                            tracing::warn!(error = %err, "Olm attempt sweep failed");
                            break;
                        }
                        Err(_) => break,
                    }
                }
                for _ in 0..100 {
                    match tokio::time::timeout(Duration::from_secs(5), adm.expire_received_olm())
                        .await
                    {
                        Ok(Ok(cleared)) if cleared < 200 => break,
                        Ok(Ok(_)) => {}
                        Ok(Err(err)) => {
                            tracing::warn!(error = %err, "Olm delivered retention sweep failed");
                            break;
                        }
                        Err(_) => break,
                    }
                }
                self.expire_stale_olm_controls().await;
            }
            for _ in 0..100 {
                match tokio::time::timeout(Duration::from_secs(5), olm_dir.expire_olm_directory())
                    .await
                {
                    Ok(Ok(0)) => break,
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(error = %err, "Olm directory sweep failed");
                        break;
                    }
                    Err(_) => break,
                }
            }
            self.maintain_olm_pending().await;
        }
    }

    /// Expires idle linked devices and notifies/revokes sessions (`expireIdleDevices`).
    pub async fn expire_idle_devices(&self, now: OffsetDateTime) {
        let Some(devices) = self.deps.devices.as_ref() else {
            return;
        };
        let warn_before = now - time::Duration::seconds(DEVICE_IDLE_WARN.as_secs() as i64);
        let revoke_before = now - time::Duration::seconds(DEVICE_IDLE_REVOKE.as_secs() as i64);
        let (warned, revoked) = match devices
            .expire_idle_devices(warn_before, revoke_before)
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                tracing::warn!(error = %err, "idle device sweep failed");
                return;
            }
        };
        for d in &warned {
            let info = device_info(d, "");
            let expires_at = d.last_seen_at.unix_timestamp() + DEVICE_IDLE_REVOKE.as_secs() as i64;
            self.notify_devices(
                &d.principal,
                DeviceEvent {
                    event: DEVICE_EVENT_EXPIRY_WARNING.to_string(),
                    device: Some(info),
                    expires_at,
                    ..Default::default()
                },
            );
        }
        let mut by_principal: HashMap<String, Vec<Device>> = HashMap::new();
        for d in revoked {
            by_principal.entry(d.principal.clone()).or_default().push(d);
        }
        for (principal, list) in by_principal {
            self.after_devices_revoked(&principal, &list, DEVICE_REVOKED_IDLE, "system")
                .await;
        }
    }

    /// Closes abandoned Olm deliveries and warns if pending ciphertext budget
    /// exceeds 80% (`maintainOlmPending`).
    pub async fn maintain_olm_pending(&self) {
        let Some(adm) = self.deps.olm_admission.as_ref() else {
            return;
        };
        for _ in 0..100 {
            match tokio::time::timeout(
                Duration::from_secs(5),
                adm.expire_abandoned_olm_deliveries(),
            )
            .await
            {
                Ok(Ok(closed)) if closed < 1000 => break,
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(error = %err, "Olm abandoned delivery sweep failed");
                    break;
                }
                Err(_) => break,
            }
        }
        match adm.olm_pending_usage().await {
            Ok((used, limit))
                if limit > 0 && used.saturating_mul(10) >= limit.saturating_mul(8) =>
            {
                tracing::warn!(
                    pending_bytes = used,
                    limit_bytes = limit,
                    "Olm pending ciphertext budget nearly exhausted: encrypted messages and voice key updates will be refused when it is full"
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(error = %err, "Olm pending usage check failed");
            }
        }
    }

    /// Reports whether channel media E2EE and Olm directory + admission are all active.
    #[must_use]
    pub fn media_e2ee_available(&self) -> bool {
        self.deps.media_e2ee && self.deps.olm_admission_enabled && self.olm_directory().is_some()
    }

    /// Logs a startup warning when end-to-end encryption is unavailable
    /// (`ReportE2EEAvailability` in `device_expiry.go`).
    pub fn report_e2ee_availability(&self) {
        if self.media_e2ee_available() {
            return;
        }
        let reason = if self.tls_fingerprint().is_empty() {
            "tls_enabled is false (keys are bound to the server's TLS certificate)"
        } else if self.deps.devices.is_none() {
            "the device store (database) is unavailable"
        } else {
            "the signed device directory is unavailable"
        };
        tracing::warn!(
            reason,
            "end-to-end encryption is UNAVAILABLE on this server: channel voice and secure direct/group messages will be refused"
        );
    }
}

/// Ensures HMAC helper stays available for tests and cross-verification.
#[allow(dead_code)]
fn _hmac_smoke(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let k = hmac::Key::new(hmac::HMAC_SHA256, key);
    let tag = hmac::sign(&k, msg);
    let mut out = [0u8; 32];
    out.copy_from_slice(tag.as_ref());
    out
}
