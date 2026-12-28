//! Authenticated Olm device directory, message admission handlers, per-device
//! and per-account rate budgets, and coalesced delivery doorbells (port of
//! `internal/server/olm_admission.go`, `olm_directory.go`, and `olm_rate.go`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use noxa_admission::{Copy as AdmissionCopy, Manifest, Receipt, Roster, Target};
use noxa_auth::load_public_key;
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_gocompat_json as go_json;
use noxa_netproto::{
    Frame, MSG_OLM_ADMISSION_REQUEST, MSG_OLM_ADMISSION_RESULT, MSG_OLM_DIRECTORY_REQUEST,
    MSG_OLM_DIRECTORY_RESULT, OlmAdmissionRequest, OlmAdmissionResult, OlmDirectoryResult,
    decode_olm_admission_request, decode_olm_directory_request,
};
use noxa_olmdir::server_binding;
use noxa_store::{
    OlmDeliveredDevice, OlmDeliveryPage, OlmKeyLifecycle, OlmRosterSnapshot, OlmSource,
    encode_olm_key_lifecycle,
};

use crate::deps::{BackendError, OlmDirectoryStore};
use crate::hub::{Client, DispatchError, ERR_CODE_MALFORMED, TcpServer, event_envelope};
use crate::sync_utils::SlidingRateLimiter;

/// Fixed window for Olm admission budgets (10 seconds).
pub const OLM_BUDGET_WINDOW: Duration = Duration::from_secs(10);

/// Per-device control begins per window.
pub const OLM_CONTROL_BEGINS: usize = 48;

/// Per-device admission frames per window.
pub const OLM_ADMISSION_FRAMES: usize = 120;

/// Per-device drain (`deliveries` / `receive_ack`) frames per window.
pub const OLM_DRAIN_FRAMES: usize = 120;

/// Per-account control begins per window (2.5x one device).
pub const OLM_ACCOUNT_CONTROL_BEGINS: usize = 120;

/// Per-account admission frames per window (2.5x one device).
pub const OLM_ACCOUNT_ADMISSION_FRAMES: usize = 300;

/// Control begins per `(sender_account, target_device)` per window.
pub const OLM_CONTROLS_PER_TARGET: usize = 12;

/// Maximum encrypted voice channel members used for dynamic rekey scaling.
pub const MEDIA_E2EE_MAX_VOICE: usize = 64;

/// Coalescing interval for `olm_pending` delivery doorbells (250 ms).
pub const OLM_DOORBELL_INTERVAL: Duration = Duration::from_millis(250);

/// Broadcast event type for coalesced Olm pending delivery doorbells.
pub const EVENT_OLM_PENDING: &str = "olm_pending";

/// Per-device, per-account, and per-target Olm admission rate budgets
/// (`olmBudgets` in `olm_rate.go`).
pub struct OlmBudgets {
    pub control: SlidingRateLimiter,
    pub admission: SlidingRateLimiter,
    pub drain: SlidingRateLimiter,
    pub account_control: SlidingRateLimiter,
    pub account_admission: SlidingRateLimiter,
    pub per_target: SlidingRateLimiter,
}

impl Default for OlmBudgets {
    fn default() -> Self {
        Self::new()
    }
}

impl OlmBudgets {
    #[must_use]
    pub fn new() -> Self {
        Self {
            control: SlidingRateLimiter::new(OLM_CONTROL_BEGINS, OLM_BUDGET_WINDOW),
            admission: SlidingRateLimiter::new(OLM_ADMISSION_FRAMES, OLM_BUDGET_WINDOW),
            drain: SlidingRateLimiter::new(OLM_DRAIN_FRAMES, OLM_BUDGET_WINDOW),
            account_control: SlidingRateLimiter::new(OLM_ACCOUNT_CONTROL_BEGINS, OLM_BUDGET_WINDOW),
            account_admission: SlidingRateLimiter::new(
                OLM_ACCOUNT_ADMISSION_FRAMES,
                OLM_BUDGET_WINDOW,
            ),
            per_target: SlidingRateLimiter::new(OLM_CONTROLS_PER_TARGET, OLM_BUDGET_WINDOW),
        }
    }
}

/// Charges `device` first and then `account`, refunding `device` if `account`
/// denies so a refused account never consumes a sibling device's budget.
fn charge_both(
    device: &SlidingRateLimiter,
    account: &SlidingRateLimiter,
    device_key: &str,
    account_key: &str,
    now: Instant,
    device_limit: usize,
    account_limit: usize,
) -> bool {
    if !device.allow_limit(device_key, now, device_limit) {
        return false;
    }
    if !account.allow_limit(account_key, now, account_limit) {
        device.refund(device_key, now);
        return false;
    }
    true
}

/// Extracts the single non-local target `(principal\0device)` of a control manifest.
fn control_target(m: &Manifest) -> String {
    for t in &m.targets {
        if !t.local {
            return format!("{}\0{}", t.principal, t.device);
        }
    }
    String::new()
}

/// Tracks active encrypted voice seats per channel for Olm rekey budget scaling
/// (wired by Wave 6D media E2EE offers; safely defaults to 0).
#[derive(Default)]
pub struct MediaSeatTracker {
    channels: Mutex<HashMap<i64, HashSet<String>>>,
}

impl MediaSeatTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn join(&self, channel_id: i64, client_id: &str) {
        if channel_id <= 0 || client_id.is_empty() {
            return;
        }
        self.channels
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(channel_id)
            .or_default()
            .insert(client_id.to_owned());
    }

    pub fn leave(&self, channel_id: i64, client_id: &str) {
        let mut map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(set) = map.get_mut(&channel_id) {
            set.remove(client_id);
            if set.is_empty() {
                map.remove(&channel_id);
            }
        }
    }

    pub fn remove_client(&self, client_id: &str) {
        let mut map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, set| {
            set.remove(client_id);
            !set.is_empty()
        });
    }

    #[must_use]
    pub fn others(&self, channel_id: i64, exclude_client_id: &str) -> usize {
        let map = self.channels.lock().unwrap_or_else(|e| e.into_inner());
        let Some(set) = map.get(&channel_id) else {
            return 0;
        };
        let n = set.len();
        if set.contains(exclude_client_id) {
            n.saturating_sub(1)
        } else {
            n
        }
    }
}

/// Coalesces `olm_pending` doorbell rings per target device to at most one per
/// [`OLM_DOORBELL_INTERVAL`] (`olmDoorbells` in `olm_rate.go`).
#[derive(Default)]
pub struct OlmDoorbells {
    inner: Mutex<OlmDoorbellsInner>,
}

#[derive(Default)]
struct OlmDoorbellsInner {
    last: HashMap<String, Instant>,
    pending: HashSet<String>,
}

impl OlmDoorbells {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

// --- Go-compatible JSON wire encoders for OlmAdmissionResult.data ---

fn encode_receipt_json(r: &Receipt) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(br#"{"state":"#);
    go_json::write_string(&mut out, &r.state);
    out.extend_from_slice(br#","attempt_id":"#);
    go_json::write_string(&mut out, &r.attempt_id);
    out.extend_from_slice(br#","digest":"#);
    go_json::write_string(&mut out, &r.digest);
    out.extend_from_slice(br#","server":"#);
    go_json::write_string(&mut out, &r.server);
    out.extend_from_slice(format!(r#","account_epoch":{}"#, r.account_epoch).as_bytes());
    out.extend_from_slice(br#","logical_id":"#);
    go_json::write_string(&mut out, &r.logical_id);
    if !r.message_id.is_empty() {
        out.extend_from_slice(br#","message_id":"#);
        go_json::write_string(&mut out, &r.message_id);
    }
    if !r.reason.is_empty() {
        out.extend_from_slice(br#","reason":"#);
        go_json::write_string(&mut out, &r.reason);
    }
    out.push(b'}');
    out
}

fn encode_roster_json(r: &Roster, out: &mut Vec<u8>) {
    out.extend_from_slice(br#"{"principal":"#);
    go_json::write_string(out, &r.principal);
    out.extend_from_slice(format!(r#","version":{}}}"#, r.version).as_bytes());
}

fn encode_target_json(t: &Target, out: &mut Vec<u8>) {
    out.extend_from_slice(br#"{"principal":"#);
    go_json::write_string(out, &t.principal);
    out.extend_from_slice(br#","device":"#);
    go_json::write_string(out, &t.device);
    out.extend_from_slice(
        format!(r#","account_epoch":{},"identity":"#, t.account_epoch).as_bytes(),
    );
    go_json::write_string(out, &t.identity);
    if t.local {
        out.extend_from_slice(br#","local":true"#);
    }
    out.push(b'}');
}

fn encode_snapshot_json(s: &OlmRosterSnapshot) -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.push(b'{');
    let mut first = true;
    if s.revision != 0 {
        out.extend_from_slice(format!(r#""revision":{}"#, s.revision).as_bytes());
        first = false;
    }
    if s.epoch != 0 {
        if !first {
            out.push(b',');
        }
        out.extend_from_slice(format!(r#""epoch":{}"#, s.epoch).as_bytes());
        first = false;
    }
    if !first {
        out.push(b',');
    }
    out.extend_from_slice(br#""rosters":["#);
    for (i, r) in s.rosters.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        encode_roster_json(r, &mut out);
    }
    out.extend_from_slice(br#"],"targets":["#);
    for (i, t) in s.targets.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        encode_target_json(t, &mut out);
    }
    out.extend_from_slice(br#"]}"#);
    out
}

fn encode_manifest_json(m: &Manifest) -> Vec<u8> {
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(br#"{"version":"#);
    go_json::write_string(&mut out, &m.version);
    out.extend_from_slice(br#","server":"#);
    go_json::write_string(&mut out, &m.server);
    out.extend_from_slice(br#","sender":"#);
    go_json::write_string(&mut out, &m.sender);
    out.extend_from_slice(br#","device":"#);
    go_json::write_string(&mut out, &m.device);
    out.extend_from_slice(
        format!(r#","account_epoch":{},"attempt_id":"#, m.account_epoch).as_bytes(),
    );
    go_json::write_string(&mut out, &m.attempt_id);
    out.extend_from_slice(br#","logical_id":"#);
    go_json::write_string(&mut out, &m.logical_id);
    if !m.purpose.is_empty() {
        out.extend_from_slice(br#","purpose":"#);
        go_json::write_string(&mut out, &m.purpose);
    }
    if !m.reference.is_empty() {
        out.extend_from_slice(br#","reference":"#);
        go_json::write_string(&mut out, &m.reference);
    }
    out.extend_from_slice(br#","scope":"#);
    go_json::write_string(&mut out, &m.scope);
    if !m.peer.is_empty() {
        out.extend_from_slice(br#","peer":"#);
        go_json::write_string(&mut out, &m.peer);
    }
    if !m.conversation.is_empty() {
        out.extend_from_slice(br#","conversation":"#);
        go_json::write_string(&mut out, &m.conversation);
    }
    if m.revision != 0 {
        out.extend_from_slice(format!(r#","revision":{}"#, m.revision).as_bytes());
    }
    if m.epoch != 0 {
        out.extend_from_slice(format!(r#","epoch":{}"#, m.epoch).as_bytes());
    }
    if m.deadline != 0 {
        out.extend_from_slice(format!(r#","deadline":{}"#, m.deadline).as_bytes());
    }
    out.extend_from_slice(br#","rosters":["#);
    for (i, r) in m.rosters.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        encode_roster_json(r, &mut out);
    }
    out.extend_from_slice(br#"],"targets":["#);
    for (i, t) in m.targets.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        encode_target_json(t, &mut out);
    }
    out.extend_from_slice(br#"],"parts":["#);
    for (i, p) in m.parts.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(br#"{"digest":"#);
        go_json::write_string(&mut out, &p.digest);
        out.extend_from_slice(format!(r#","length":{}}}"#, p.length).as_bytes());
    }
    out.extend_from_slice(br#"]}"#);
    out
}

fn encode_copy_json(c: &AdmissionCopy) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + c.envelope.as_ref().map_or(0, Vec::len));
    out.extend_from_slice(br#"{"principal":"#);
    go_json::write_string(&mut out, &c.principal);
    out.extend_from_slice(br#","device":"#);
    go_json::write_string(&mut out, &c.device);
    out.extend_from_slice(format!(r#","account_epoch":{}"#, c.account_epoch).as_bytes());
    if !c.session_id.is_empty() {
        out.extend_from_slice(br#","session_id":"#);
        go_json::write_string(&mut out, &c.session_id);
    }
    if !c.claim_id.is_empty() {
        out.extend_from_slice(br#","claim_id":"#);
        go_json::write_string(&mut out, &c.claim_id);
    }
    out.extend_from_slice(br#","envelope":"#);
    match &c.envelope {
        Some(raw) if !raw.is_empty() => out.extend_from_slice(raw),
        _ => out.extend_from_slice(b"null"),
    }
    out.push(b'}');
    out
}

fn encode_delivery_page_json(page: &OlmDeliveryPage) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(512);
    out.extend_from_slice(br#"{"deliveries":["#);
    for (i, d) in page.deliveries.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        let sb = serde_json::to_vec(&d.source_bundle).map_err(|e| e.to_string())?;
        let tb = serde_json::to_vec(&d.target_bundle).map_err(|e| e.to_string())?;
        out.extend_from_slice(br#"{"id":"#);
        go_json::write_string(&mut out, &d.id);
        out.extend_from_slice(br#","digest":"#);
        go_json::write_string(&mut out, &d.digest);
        out.extend_from_slice(br#","source_bundle":"#);
        out.extend_from_slice(&sb);
        out.extend_from_slice(br#","target_bundle":"#);
        out.extend_from_slice(&tb);
        out.extend_from_slice(br#","manifest":"#);
        out.extend_from_slice(&encode_manifest_json(&d.manifest));
        out.extend_from_slice(br#","copy":"#);
        out.extend_from_slice(&encode_copy_json(&d.copy));
        out.push(b'}');
    }
    out.extend_from_slice(br#"]"#);
    if !page.after.is_empty() {
        out.extend_from_slice(br#","after":"#);
        go_json::write_string(&mut out, &page.after);
    }
    if page.has_more {
        out.extend_from_slice(br#","has_more":true"#);
    }
    out.push(b'}');
    Ok(out)
}

fn encode_key_lifecycles_json(items: &[OlmKeyLifecycle]) -> Vec<u8> {
    let mut out = Vec::with_capacity(items.len() * 192 + 2);
    out.push(b'[');
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&encode_olm_key_lifecycle(item));
    }
    out.push(b']');
    out
}

impl TcpServer {
    /// Returns the Olm directory store and canonical TLS server binding if both
    /// are available (`olmDirectory` in `olm_directory.go`).
    #[must_use]
    pub fn olm_directory(&self) -> Option<(Arc<dyn OlmDirectoryStore>, String)> {
        let dir = self.deps.olm_directory.as_ref()?;
        let binding = server_binding(&self.tls_fingerprint()).ok()?;
        Some((Arc::clone(dir), binding))
    }

    /// Handles `MsgOlmDirectoryRequest` (`handleOlmDirectory` in `olm_directory.go`).
    pub async fn handle_olm_directory(
        &self,
        client: &Client,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let req = match decode_olm_directory_request(Some(frame)) {
            Ok(r) => r,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        MSG_OLM_DIRECTORY_REQUEST,
                        ERR_CODE_MALFORMED,
                        "invalid Olm directory request",
                    )
                    .await;
            }
        };
        let mut response = OlmDirectoryResult {
            request_id: req.request_id.clone(),
            action: req.action.clone(),
            claim_until: req.claim_until,
            ..Default::default()
        };

        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            response.error = match err {
                AuthzError::RoleForbidden => "authority-required".to_string(),
                _ => "unavailable".to_string(),
            };
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        }
        if !client.is_authed() || client.session_revoked() || client.rules_blocked() {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        }
        let Some((db, binding)) = self.olm_directory() else {
            response.error = "unavailable".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        };
        let Some(devices) = self.deps.devices.as_ref() else {
            response.error = "unavailable".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        };
        let principal = client.unique_id();
        let device_id = client.current_device_id();
        if principal.is_empty() || device_id.is_empty() {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        }
        if !self
            .chat_rate
            .allow(&format!("{principal}:olm-directory"), Instant::now())
        {
            response.error = "rate-limit".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        }
        let d = match tokio::time::timeout(
            Duration::from_secs(5),
            devices.device_by_id(&principal, &device_id),
        )
        .await
        {
            Ok(Ok(d)) if d.active() => d,
            _ => {
                response.error = "authority-required".to_string();
                return self
                    .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                    .await;
            }
        };
        let session_key = client.device_session_key();
        if session_key.is_empty() || !client.key_proven() {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        }
        let Ok(signed) = load_public_key(&session_key) else {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        };
        let Ok(registered) = load_public_key(&d.ed25519_public) else {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        };
        if signed != registered {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                .await;
        }

        let op_res: Result<(), BackendError> = match req.action.as_str() {
            "publish" => {
                let Some(bundle) = req.bundle.as_ref() else {
                    response.error = "invalid".to_string();
                    return self
                        .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                        .await;
                };
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    db.publish_olm_bundle(&principal, &device_id, &binding, bundle),
                )
                .await
                {
                    Ok(r) => r,
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "own_state" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    db.own_olm_bundle(&principal, &device_id),
                )
                .await
                {
                    Ok(Ok(own)) => {
                        response.bundle = Some(own);
                        Ok(())
                    }
                    Ok(Err(BackendError::NotFound)) => {
                        response.error = "absent".to_string();
                        return self
                            .write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
                            .await;
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            _ => {
                let expected_epoch = (req.account_epoch > 0).then_some(req.account_epoch);
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    db.claim_olm_key(
                        &principal,
                        &device_id,
                        &req.principal,
                        &req.device_id,
                        &req.request_id,
                        req.claim_until,
                        &binding,
                        expected_epoch,
                    ),
                )
                .await
                {
                    Ok(Ok(claim)) => {
                        response.bundle = Some(claim.bundle);
                        response.key_id = claim.key_id;
                        Ok(())
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
        };

        response.error = match op_res {
            Ok(()) => String::new(),
            Err(BackendError::OlmAuthority) => "authority-required".to_string(),
            Err(BackendError::OlmConflict) => "conflict".to_string(),
            Err(BackendError::OlmAccountChanged) => "account-change-required".to_string(),
            Err(BackendError::OlmExhausted) => "exhausted".to_string(),
            Err(BackendError::OlmInvalid) => "invalid".to_string(),
            Err(BackendError::OlmLimit) => "limit".to_string(),
            Err(_) => "unavailable".to_string(),
        };
        self.write_message(client, MSG_OLM_DIRECTORY_RESULT, &response)
            .await
    }

    /// Handles `MsgOlmAdmissionRequest` (`handleOlmAdmission` in `olm_admission.go`).
    pub async fn handle_olm_admission(
        &self,
        client: &Client,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        if !self.deps.olm_admission_enabled {
            return self
                .send_error_for(
                    client,
                    MSG_OLM_ADMISSION_REQUEST,
                    ERR_CODE_MALFORMED,
                    "Olm admission unavailable",
                )
                .await;
        }
        let req = match decode_olm_admission_request(Some(frame)) {
            Ok(r) => r,
            Err(_) => {
                return self
                    .send_error_for(
                        client,
                        MSG_OLM_ADMISSION_REQUEST,
                        ERR_CODE_MALFORMED,
                        "invalid Olm admission request",
                    )
                    .await;
            }
        };
        let mut response = OlmAdmissionResult {
            request_id: req.request_id.clone(),
            action: req.action.clone(),
            ..Default::default()
        };

        if self.deps.authority.is_some()
            && let Err(err) = self.require_role_session(client)
        {
            response.error = match err {
                AuthzError::RoleForbidden => "authority-required".to_string(),
                _ => "unavailable".to_string(),
            };
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        }
        if !client.is_authed() || client.session_revoked() || client.rules_blocked() {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        }
        let Some((_, binding)) = self.olm_directory() else {
            response.error = "unavailable".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        };
        let Some(adm) = self.deps.olm_admission.as_ref() else {
            response.error = "unavailable".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        };
        let signing = client.device_session_key();
        if signing.is_empty() || !client.key_proven() {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        }
        let source = OlmSource {
            server: binding,
            principal: client.unique_id(),
            device: client.current_device_id(),
            signing,
            account_epoch: req.account_epoch,
            allow_groups: client.user_id() > 0,
        };
        if source.device.is_empty() || source.principal.is_empty() {
            response.error = "authority-required".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        }
        // Not a rate decision: an invisible session never sends controls.
        if req.action == "begin"
            && req
                .manifest
                .as_ref()
                .is_some_and(|m| m.purpose == "control")
            && self.client_invisible(client)
        {
            response.error = "invisible".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        }
        if !self.allow_olm_admission(client, &source, &req) {
            response.error = "rate-limit".to_string();
            return self
                .write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
                .await;
        }

        let mut delivered: Vec<OlmDeliveredDevice> = Vec::new();
        let op_res: Result<Option<Vec<u8>>, BackendError> = match req.action.as_str() {
            "snapshot" => {
                let fut = async {
                    if !req.target_device.is_empty() {
                        adm.olm_control_snapshot(&source, &req.peer, &req.target_device)
                            .await
                    } else {
                        adm.olm_snapshot(&source, &req.scope, &req.peer, &req.conversation)
                            .await
                    }
                };
                match tokio::time::timeout(Duration::from_secs(5), fut).await {
                    Ok(Ok(snap)) => Ok(Some(encode_snapshot_json(&snap))),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "begin" => {
                let Some(m) = req.manifest.as_ref() else {
                    return self
                        .send_error_for(
                            client,
                            MSG_OLM_ADMISSION_REQUEST,
                            ERR_CODE_MALFORMED,
                            "invalid Olm admission request",
                        )
                        .await;
                };
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.begin_olm_attempt(&source, m),
                )
                .await
                {
                    Ok(Ok(receipt)) => Ok(Some(encode_receipt_json(&receipt))),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "put_part" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.put_olm_part(&source, &req.attempt_id, req.part as usize, &req.data),
                )
                .await
                {
                    Ok(Ok(())) => Ok(None),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "finalize" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.finalize_olm_attempt_delivered(&source, &req.attempt_id),
                )
                .await
                {
                    Ok(Ok((receipt, del))) => {
                        delivered = del;
                        Ok(Some(encode_receipt_json(&receipt)))
                    }
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "status" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.olm_attempt_status(&source, &req.attempt_id),
                )
                .await
                {
                    Ok(Ok(receipt)) => Ok(Some(encode_receipt_json(&receipt))),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "abort" => {
                let Some(m) = req.manifest.as_ref() else {
                    return self
                        .send_error_for(
                            client,
                            MSG_OLM_ADMISSION_REQUEST,
                            ERR_CODE_MALFORMED,
                            "invalid Olm admission request",
                        )
                        .await;
                };
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.abort_olm_attempt(&source, m),
                )
                .await
                {
                    Ok(Ok(receipt)) => Ok(Some(encode_receipt_json(&receipt))),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "retire_receipt" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.retire_olm_receipt(&source, &req.attempt_id, &req.digest),
                )
                .await
                {
                    Ok(Ok(retired_at)) => Ok(Some(retired_at.to_string().into_bytes())),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "receive_ack" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.ack_olm_delivery(&source, &req.delivery_id, &req.digest),
                )
                .await
                {
                    Ok(Ok(())) => Ok(None),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "close_keys" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.close_olm_keys(&source, &req.keys),
                )
                .await
                {
                    Ok(Ok(closed)) => Ok(Some(encode_key_lifecycles_json(&closed))),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "reset" => {
                let (Some(reset), Some(bundle)) = (req.reset.as_ref(), req.bundle.as_ref()) else {
                    return self
                        .send_error_for(
                            client,
                            MSG_OLM_ADMISSION_REQUEST,
                            ERR_CODE_MALFORMED,
                            "invalid Olm admission request",
                        )
                        .await;
                };
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.reset_olm_account(&source, reset, bundle),
                )
                .await
                {
                    Ok(Ok(receipt)) => serde_json::to_vec(&receipt)
                        .map(Some)
                        .map_err(|e| BackendError::Internal(e.to_string())),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "reset_chain" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.olm_reset_chain(&source, &req.target_device, req.after_epoch),
                )
                .await
                {
                    Ok(Ok(chain)) => serde_json::to_vec(&chain)
                        .map(Some)
                        .map_err(|e| BackendError::Internal(e.to_string())),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            "deliveries" => {
                match tokio::time::timeout(
                    Duration::from_secs(5),
                    adm.olm_deliveries_page(&source, &req.after),
                )
                .await
                {
                    Ok(Ok(page)) => encode_delivery_page_json(&page)
                        .map(Some)
                        .map_err(BackendError::Internal),
                    Ok(Err(err)) => Err(err),
                    Err(_) => Err(BackendError::Unavailable("timeout".into())),
                }
            }
            _ => Err(BackendError::AdmissionInvalid),
        };

        // Queue doorbells asynchronously (never writes inline on sender's task).
        if !delivered.is_empty() {
            self.ring_olm_doorbells(&delivered);
        }

        match op_res {
            Ok(data) => {
                response.data = data;
            }
            Err(err) => {
                response.error = match err {
                    BackendError::OlmAuthority => "authority-required".to_string(),
                    BackendError::OlmConflict => "conflict".to_string(),
                    BackendError::OlmAccountChanged => "account-change-required".to_string(),
                    BackendError::OlmExhausted => "exhausted".to_string(),
                    BackendError::OlmLimit => "limit".to_string(),
                    BackendError::OlmIncomplete => "incomplete".to_string(),
                    BackendError::OlmRetired => "retired".to_string(),
                    BackendError::AdmissionInvalid | BackendError::OlmInvalid => {
                        "invalid".to_string()
                    }
                    BackendError::NotFound => "absent".to_string(),
                    _ => "unavailable".to_string(),
                };
            }
        }
        self.write_message(client, MSG_OLM_ADMISSION_RESULT, &response)
            .await
    }

    /// Charges one Olm admission request to its device, account, and per-target
    /// budgets (`allowOlmAdmission` in `olm_rate.go`).
    pub fn allow_olm_admission(
        &self,
        client: &Client,
        source: &OlmSource,
        req: &OlmAdmissionRequest,
    ) -> bool {
        if self.chat_rate.max_events() == 0 {
            return true;
        }
        let b = &self.olm_budget;
        let now = Instant::now();
        let device_key = format!("{}\0{}", source.principal, source.device);
        match req.action.as_str() {
            "begin" => {
                if let Some(m) = req.manifest.as_ref()
                    && m.purpose == "control"
                {
                    let controls = OLM_CONTROL_BEGINS.max(2 * self.voice_recipients(client));
                    if !charge_both(
                        &b.control,
                        &b.account_control,
                        &device_key,
                        &source.principal,
                        now,
                        controls,
                        controls * 5 / 2,
                    ) {
                        return false;
                    }
                    let target_key = format!("{}\0{}", source.principal, control_target(m));
                    if !b.per_target.allow_or_skip(&target_key, now) {
                        b.control.refund(&device_key, now);
                        b.account_control.refund(&source.principal, now);
                        return false;
                    }
                    return true;
                }
                let chat_limit = self.chat_action_limit(client);
                self.chat_rate
                    .allow_limit(&source.principal, now, chat_limit)
            }
            "deliveries" | "receive_ack" => b.drain.allow(&device_key, now),
            _ => {
                let frames = OLM_ADMISSION_FRAMES.max(6 * self.voice_recipients(client));
                charge_both(
                    &b.admission,
                    &b.account_admission,
                    &device_key,
                    &source.principal,
                    now,
                    frames,
                    frames * 5 / 2,
                )
            }
        }
    }

    fn chat_action_limit(&self, client: &Client) -> usize {
        let base = self.chat_rate.max_events();
        if base == 0 {
            return 0;
        }
        if client.is_bot()
            && self.role_evaluator().is_ok_and(|e| {
                e.evaluate(client.user_id(), 0, &Capability::ADMINISTRATOR)
                    .allowed
            })
        {
            return base.saturating_mul(4);
        }
        base
    }

    /// Number of other encrypted voice seats in `client`'s channel, bounded by
    /// [`MEDIA_E2EE_MAX_VOICE`].
    #[must_use]
    pub fn voice_recipients(&self, client: &Client) -> usize {
        let Some(sm) = self.deps.state.as_ref() else {
            return 0;
        };
        let Some((ch, _)) = sm.client_channel_state(&client.id()) else {
            return 0;
        };
        if ch <= 0 {
            return 0;
        }
        self.media_seats
            .others(ch, &client.id())
            .min(MEDIA_E2EE_MAX_VOICE)
    }

    /// Reports whether `client` is currently invisible (`clientInvisible`).
    #[must_use]
    pub fn client_invisible(&self, client: &Client) -> bool {
        let Some(sm) = self.deps.state.as_ref() else {
            return false;
        };
        sm.get_client(&client.id())
            .is_some_and(|c| sm.presence_hidden(&c))
    }

    /// Queues coalesced `olm_pending` doorbells for every delivered device.
    pub fn ring_olm_doorbells(&self, delivered: &[OlmDeliveredDevice]) {
        for d in delivered {
            self.ring_olm_device(format!("{}\0{}", d.principal, d.device));
        }
    }

    fn prune_olm_doorbells_locked(db: &mut OlmDoorbellsInner, now: Instant) {
        if db.last.len() <= 8192 {
            return;
        }
        let pending = db.pending.clone();
        db.last.retain(|k, &mut t| {
            now.saturating_duration_since(t) <= OLM_DOORBELL_INTERVAL || pending.contains(k)
        });
        // Under a burst of > 8192 distinct keys within one interval, evict the
        // oldest non-pending entries so memory stays strictly bounded.
        if db.last.len() > 8192 {
            let mut evictable: Vec<(Instant, String)> = db
                .last
                .iter()
                .filter(|(k, _)| !pending.contains(*k))
                .map(|(k, &t)| (t, k.clone()))
                .collect();
            evictable.sort_by_key(|(t, _)| *t);
            let excess = db.last.len().saturating_sub(8192);
            for (_, k) in evictable.into_iter().take(excess) {
                db.last.remove(&k);
            }
        }
    }

    fn ring_olm_device(&self, key: String) {
        let now = Instant::now();
        let spawn_ctx = self
            .weak_self()
            .zip(tokio::runtime::Handle::try_current().ok());
        let wait_opt = {
            let mut db = self
                .olm_doorbell
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(&last) = db.last.get(&key) {
                let elapsed = now.saturating_duration_since(last);
                if elapsed < OLM_DOORBELL_INTERVAL {
                    if spawn_ctx.is_none() {
                        return;
                    }
                    let wait = OLM_DOORBELL_INTERVAL - elapsed;
                    if db.pending.insert(key.clone()) {
                        Some(wait)
                    } else {
                        return;
                    }
                } else {
                    db.last.insert(key.clone(), now);
                    Self::prune_olm_doorbells_locked(&mut db, now);
                    None
                }
            } else {
                db.last.insert(key.clone(), now);
                Self::prune_olm_doorbells_locked(&mut db, now);
                None
            }
        };

        if let Some(wait) = wait_opt {
            if let Some((weak, handle)) = spawn_ctx {
                handle.spawn(async move {
                    tokio::time::sleep(wait).await;
                    let Some(srv) = weak.upgrade() else {
                        return;
                    };
                    {
                        let now_flush = Instant::now();
                        let mut db = srv
                            .olm_doorbell
                            .inner
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        db.pending.remove(&key);
                        db.last.insert(key.clone(), now_flush);
                        TcpServer::prune_olm_doorbells_locked(&mut db, now_flush);
                    }
                    srv.deliver_olm_doorbell(&key);
                });
            }
            return;
        }
        self.deliver_olm_doorbell(&key);
    }

    fn deliver_olm_doorbell(&self, key: &str) {
        let Some(bc) = self.deps.broadcast.as_ref() else {
            return;
        };
        let Ok(payload) = event_envelope(EVENT_OLM_PENDING, &serde_json::json!({})) else {
            return;
        };
        let Some((principal, device)) = key.split_once('\0') else {
            return;
        };
        if device.is_empty() {
            return;
        }
        for c in self.device_sessions.of(device) {
            if c.is_authed() && c.unique_id() == principal && c.current_device_id() == device {
                let _ = bc.broadcast_to_client(&c.id(), &payload);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deps::Deps;
    use noxa_config::Config;

    #[test]
    fn olm_doorbell_prunes_new_keys_and_never_poisons_pending_without_runtime() {
        let server = TcpServer::new(Config::default(), Deps::default());
        // Insert 9,000 distinct new keys: `last` must remain bounded at <= 8192.
        for i in 0..9_000 {
            server.ring_olm_device(format!("user-{i}\0dev-{i}"));
        }
        {
            let db = server.olm_doorbell.inner.lock().unwrap();
            assert!(
                db.last.len() <= 8192,
                "doorbell map grew unbounded: {}",
                db.last.len()
            );
        }

        // Calling ring_olm_device twice rapidly outside a Tokio runtime must
        // not poison `db.pending` since no flush task can be spawned.
        server.ring_olm_device("alice\0dev1".to_string());
        server.ring_olm_device("alice\0dev1".to_string());
        {
            let db = server.olm_doorbell.inner.lock().unwrap();
            assert!(
                !db.pending.contains("alice\0dev1"),
                "pending must not be poisoned when no runtime is active"
            );
        }
    }
}
