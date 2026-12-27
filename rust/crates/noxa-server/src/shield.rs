//! Anti-raid ingress shield and per-connection proof-of-work challenges
//! (port of `internal/server/ingress_shield.go`).

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_auth::IntegrationPrincipal;
use noxa_authorization::{Capability, Error as AuthzError};
use noxa_config::{Config, INGRESS_SHIELD_AUTO, INGRESS_SHIELD_ON, IngressShieldSettings};
use noxa_gocompat_time::Time;
use noxa_netproto::{
    AuthResponse, Authenticate, CLIENT_FEATURE_POW, CLIENT_FEATURE_RETRY_HINT,
    CONTROL_CLOSE_PREAUTH_REJECTED, CONTROL_CLOSE_SHUTDOWN, Frame, IngressShieldSet,
    IngressShieldStatus, MSG_AUTH_RESPONSE, MSG_AUTH_SIGNATURE, MSG_AUTHENTICATE,
    MSG_DEVICE_REQUEST, MSG_INGRESS_SHIELD_RESULT, MSG_POW_CHALLENGE, MessageType, POW_ALGORITHM,
    POW_PREFIX_BYTES, PowChallenge, REASON_INGRESS_SHIELD_BUSY, REASON_INGRESS_SHIELD_UPDATE,
    decode, pow_solution_valid, restarting_reason,
};
use subtle::ConstantTimeEq;

use crate::config_overview::shutdown_seconds;
use crate::hub::{
    Client, DispatchError, ERR_CODE_MALFORMED, ERR_CODE_UNAVAILABLE, TcpServer, system_time_to_go,
};

/// How long a PoW challenge stays answerable (60 seconds).
pub const POW_CHALLENGE_TTL: Duration = Duration::from_secs(60);

/// Shield override labels.
pub const SHIELD_OVERRIDE_NONE: &str = "";
pub const SHIELD_OVERRIDE_ON: &str = "on";
pub const SHIELD_OVERRIDE_OFF: &str = "off";

/// Renders an override value for operators (`""` -> `"auto"`).
#[must_use]
pub fn shield_override_label(override_mode: &str) -> &str {
    if override_mode == SHIELD_OVERRIDE_NONE {
        "auto"
    } else {
        override_mode
    }
}

/// Operator-facing snapshot of the ingress shield state.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct IngressShieldState {
    pub mode: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub override_mode: String,
    pub active: bool,
    /// Raised-until Unix timestamp in seconds (`0` when not in auto hold).
    #[serde(default)]
    pub until_unix: i64,
    pub difficulty: i64,
}

impl IngressShieldState {
    #[must_use]
    pub fn to_wire(&self) -> IngressShieldStatus {
        IngressShieldStatus {
            mode: self.mode.clone(),
            override_mode: shield_override_label(&self.override_mode).to_string(),
            active: self.active,
            until_unix: self.until_unix,
            difficulty: self.difficulty,
        }
    }
}

#[derive(Debug, Clone)]
struct ShieldArrival {
    at: Time,
    ip: String,
}

#[derive(Debug, Default)]
struct IngressShieldInner {
    window: VecDeque<ShieldArrival>,
    ips: HashMap<String, usize>,
    raised_until: Time,
    override_mode: String,
    reported: bool,
}

/// Rolling 1-second arrival surge detector and manual override controller.
#[derive(Debug, Default)]
pub struct IngressShield {
    inner: Mutex<IngressShieldInner>,
}

/// Transition emitted when the effective shield state flips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShieldTransition {
    pub active: bool,
    pub cause: &'static str,
}

impl IngressShield {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn record_locked(
        inner: &mut IngressShieldInner,
        ip: &str,
        now: Time,
        settings: &IngressShieldSettings,
    ) -> bool {
        let arrivals = usize::try_from(settings.arrivals).unwrap_or(0);
        let distinct_ips = usize::try_from(settings.distinct_ips).unwrap_or(0);
        let cutoff = now.add(-1_000_000_000);
        while let Some(front) = inner.window.front() {
            if front.at <= cutoff {
                let old = inner.window.pop_front().expect("checked front");
                if let Some(count) = inner.ips.get_mut(&old.ip) {
                    if *count <= 1 {
                        inner.ips.remove(&old.ip);
                    } else {
                        *count -= 1;
                    }
                }
            } else {
                break;
            }
        }
        // Intentional Go parity (`internal/server/ingress_shield.go`): the
        // window keeps at most `arrivals` entries so once `arrivals` connections
        // arrive within 1s, distinct addresses among the newest `arrivals` decide.
        while arrivals > 0 && inner.window.len() >= arrivals {
            let old = inner.window.pop_front().expect("window non-empty");
            if let Some(count) = inner.ips.get_mut(&old.ip) {
                if *count <= 1 {
                    inner.ips.remove(&old.ip);
                } else {
                    *count -= 1;
                }
            }
        }
        inner.window.push_back(ShieldArrival {
            at: now,
            ip: ip.to_owned(),
        });
        *inner.ips.entry(ip.to_owned()).or_insert(0) += 1;
        inner.window.len() >= arrivals && inner.ips.len() >= distinct_ips
    }

    fn active_locked(
        inner: &IngressShieldInner,
        settings: &IngressShieldSettings,
        now: Time,
    ) -> bool {
        match inner.override_mode.as_str() {
            SHIELD_OVERRIDE_ON => return true,
            SHIELD_OVERRIDE_OFF => return false,
            _ => {}
        }
        match settings.mode.as_str() {
            INGRESS_SHIELD_ON => true,
            INGRESS_SHIELD_AUTO => !inner.raised_until.is_zero() && now < inner.raised_until,
            _ => false,
        }
    }

    fn transition_locked(
        inner: &mut IngressShieldInner,
        settings: &IngressShieldSettings,
        now: Time,
    ) -> (bool, bool) {
        let active = Self::active_locked(inner, settings, now);
        if active == inner.reported {
            return (false, active);
        }
        inner.reported = active;
        (true, active)
    }

    /// Records a new control arrival and returns any state transitions
    /// (first expiration if any, then surge raise if any).
    pub fn note_arrival(
        &self,
        ip: &str,
        now: Time,
        settings: &IngressShieldSettings,
    ) -> Vec<ShieldTransition> {
        let mut transitions = Vec::new();
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (expired_changed, expired_active) = Self::transition_locked(&mut inner, settings, now);
        if expired_changed {
            transitions.push(ShieldTransition {
                active: expired_active,
                cause: "expired",
            });
        }
        let surge = settings.mode == INGRESS_SHIELD_AUTO
            && Self::record_locked(&mut inner, ip, now, settings);
        if surge {
            inner.raised_until = now.add(settings.hold.as_nanos());
        }
        let (changed, active) = Self::transition_locked(&mut inner, settings, now);
        if changed {
            transitions.push(ShieldTransition {
                active,
                cause: "surge",
            });
        }
        transitions
    }

    /// Reports whether the shield is active at `now`, returning an expiration
    /// transition if it just lowered.
    pub fn active(
        &self,
        now: Time,
        settings: &IngressShieldSettings,
    ) -> (bool, Option<ShieldTransition>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (changed, active) = Self::transition_locked(&mut inner, settings, now);
        let tr = changed.then_some(ShieldTransition {
            active,
            cause: "expired",
        });
        (active, tr)
    }

    /// Returns operator-facing status at `now`.
    pub fn status(
        &self,
        now: Time,
        settings: &IngressShieldSettings,
    ) -> (IngressShieldState, Option<ShieldTransition>) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (changed, active) = Self::transition_locked(&mut inner, settings, now);
        let until_unix = if settings.mode == INGRESS_SHIELD_AUTO
            && !inner.raised_until.is_zero()
            && now < inner.raised_until
        {
            inner.raised_until.unix()
        } else {
            0
        };
        let state = IngressShieldState {
            mode: settings.mode.clone(),
            override_mode: inner.override_mode.clone(),
            active,
            until_unix,
            difficulty: settings.difficulty,
        };
        let tr = changed.then_some(ShieldTransition {
            active,
            cause: "expired",
        });
        (state, tr)
    }

    /// Applies an operator override (`""`, `"on"`, or `"off"`).
    pub fn set_override(
        &self,
        override_mode: &str,
        now: Time,
        settings: &IngressShieldSettings,
    ) -> Result<(IngressShieldState, Option<ShieldTransition>), String> {
        match override_mode {
            SHIELD_OVERRIDE_NONE | SHIELD_OVERRIDE_ON | SHIELD_OVERRIDE_OFF => {}
            other => {
                return Err(format!("override {other:?} must be on, off or auto"));
            }
        }
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.override_mode = override_mode.to_string();
        let (changed, active) = Self::transition_locked(&mut inner, settings, now);
        let until_unix = if settings.mode == INGRESS_SHIELD_AUTO
            && !inner.raised_until.is_zero()
            && now < inner.raised_until
        {
            inner.raised_until.unix()
        } else {
            0
        };
        let state = IngressShieldState {
            mode: settings.mode.clone(),
            override_mode: inner.override_mode.clone(),
            active,
            until_unix,
            difficulty: settings.difficulty,
        };
        let tr = changed.then_some(ShieldTransition {
            active,
            cause: "override",
        });
        Ok((state, tr))
    }
}

/// Per-connection proof-of-work progress guarded by `Client`'s state lock.
#[derive(Debug, Default, Clone)]
pub struct PowState {
    pub prefix: Vec<u8>,
    pub difficulty: i64,
    pub expires: Option<Time>,
    pub passed: bool,
    /// Pre-auth deadline extension granted by the first challenge on this connection.
    pub window: Option<Time>,
}

impl PowState {
    /// Issues a new challenge with `prefix`, replacing any earlier challenge.
    /// The first challenge grants one bounded login window; later challenges
    /// never extend `window`.
    pub fn issue_with_prefix(
        &mut self,
        prefix: Vec<u8>,
        difficulty: i64,
        now: Time,
    ) -> PowChallenge {
        let ttl_nanos = POW_CHALLENGE_TTL.as_nanos() as i64;
        let window = self.window.unwrap_or_else(|| now.add(ttl_nanos));
        self.prefix = prefix.clone();
        self.difficulty = difficulty;
        self.expires = Some(now.add(ttl_nanos));
        self.passed = false;
        self.window = Some(window);
        PowChallenge {
            algorithm: POW_ALGORITHM.to_string(),
            prefix,
            difficulty,
            expires_in: POW_CHALLENGE_TTL.as_secs() as i64,
        }
    }

    /// Issues a new challenge with freshly generated random prefix bytes.
    pub fn issue(&mut self, difficulty: i64, now: Time) -> Result<PowChallenge, std::io::Error> {
        let mut prefix = vec![0u8; POW_PREFIX_BYTES];
        getrandom::fill(&mut prefix).map_err(|e| std::io::Error::other(e.to_string()))?;
        Ok(self.issue_with_prefix(prefix, difficulty, now))
    }

    /// Consumes the pending challenge. Any attempt consumes the prefix.
    pub fn consume(&mut self, prefix: &[u8], nonce: u64, now: Time) -> bool {
        let expected = std::mem::take(&mut self.prefix);
        let Some(expires) = self.expires else {
            return false;
        };
        if expected.is_empty() || now > expires {
            return false;
        }
        if expected.len() != prefix.len() || expected.ct_eq(prefix).unwrap_u8() != 1 {
            return false;
        }
        if !pow_solution_valid(&expected, nonce, self.difficulty) {
            return false;
        }
        self.passed = true;
        true
    }
}

pub(crate) fn random_seconds(limit: i64) -> i64 {
    if limit <= 0 {
        return 0;
    }
    let mut bytes = [0u8; 8];
    if getrandom::fill(&mut bytes).is_err() {
        return limit / 2;
    }
    let raw = u64::from_be_bytes(bytes);
    let span = u64::try_from(limit).unwrap_or(0).saturating_add(1);
    i64::try_from(raw % span).unwrap_or(0)
}

impl TcpServer {
    /// Returns the effective ingress shield settings from runtime config.
    #[must_use]
    pub fn shield_settings(&self) -> IngressShieldSettings {
        let cfg = self.cfg.read().unwrap_or_else(|e| e.into_inner());
        cfg.ingress_shield_settings()
    }

    /// Records an arrival from `ip` (already normalized) and reports any
    /// state transitions via logs, metrics, and async audit tasks.
    pub fn note_ingress_arrival(&self, ip: &str, now: Time) {
        let settings = self.shield_settings();
        for tr in self.shield.note_arrival(ip, now, &settings) {
            self.report_shield_change(tr);
        }
    }

    /// Reports whether the ingress shield is currently active.
    pub fn ingress_shield_active(&self, now: Time) -> bool {
        let settings = self.shield_settings();
        let (active, tr) = self.shield.active(now, &settings);
        if let Some(tr) = tr {
            self.report_shield_change(tr);
        }
        active
    }

    /// Returns the operator-facing ingress shield status.
    pub fn ingress_shield_status(&self, now: Time) -> IngressShieldState {
        let settings = self.shield_settings();
        let (state, tr) = self.shield.status(now, &settings);
        if let Some(tr) = tr {
            self.report_shield_change(tr);
        }
        state
    }

    /// Sets an operator override (`""` for auto, `"on"`, or `"off"`), logging
    /// and auditing the change.
    pub async fn set_ingress_shield_override(
        &self,
        actor: &str,
        override_mode: &str,
    ) -> Result<IngressShieldState, String> {
        let now = system_time_to_go(SystemTime::now());
        let settings = self.shield_settings();
        let (state, tr) = self.shield.set_override(override_mode, now, &settings)?;
        let label = shield_override_label(override_mode);
        self.audit(
            actor,
            "ingress_shield_override",
            "",
            &format!("override={label}"),
        )
        .await;
        if let Some(tr) = tr {
            self.report_shield_change(tr);
        }
        Ok(state)
    }

    fn report_shield_change(&self, tr: ShieldTransition) {
        let event = if tr.active { "raised" } else { "lowered" };
        self.metrics_sink().inc_ingress_shield(event);
        tracing::warn!(cause = tr.cause, "ingress shield {event}");
        if let Some(audit) = self.deps.audit.clone() {
            let action = format!("ingress_shield_{event}");
            let detail = format!("cause={}", tr.cause);
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let guard = self.shield_audit_tracker();
                handle.spawn(async move {
                    let _g = guard;
                    audit_with_detail(&audit, "system", &action, "", &detail, &[]).await;
                });
            }
        }
    }

    /// Returns the remaining seconds before an announced shutdown, or `0`.
    #[must_use]
    pub fn shutdown_pending_seconds(&self, now: SystemTime) -> i64 {
        let at_nanos = self
            .shutdown_at_nanos
            .load(std::sync::atomic::Ordering::SeqCst);
        if at_nanos <= 0 {
            return 0;
        }
        let target = UNIX_EPOCH + Duration::from_nanos(at_nanos as u64);
        match target.duration_since(now) {
            Ok(rem) => shutdown_seconds(rem).max(0),
            Err(_) => 0,
        }
    }

    /// Computes the reconnect jitter window in seconds (`5..=60`).
    #[must_use]
    pub fn reconnect_jitter_seconds(&self) -> i64 {
        let sessions = self
            .deps
            .state
            .as_ref()
            .map_or(0, |sm| sm.list_clients().len()) as i64;
        (sessions / 20).clamp(5, 60)
    }

    /// Pre-auth gate running before login handlers (`preauthGate` in `ingress_shield.go`).
    /// Returns `Ok(true)` if handled (do not dispatch further), `Ok(false)` to
    /// continue to the handler, or `Err(...)` to close the connection.
    pub async fn preauth_gate(
        &self,
        client: &Client,
        frame: &Frame,
        mt: MessageType,
        now: SystemTime,
    ) -> Result<bool, DispatchError> {
        if mt != MSG_AUTHENTICATE && mt != MSG_AUTH_SIGNATURE && mt != MSG_DEVICE_REQUEST {
            return Ok(false);
        }
        let go_now = system_time_to_go(now);
        let pending_secs = self.shutdown_pending_seconds(now);
        let shutting_down = pending_secs > 0;
        let shield = !shutting_down && !client.pow_passed() && self.ingress_shield_active(go_now);
        if !shutting_down && !shield {
            return Ok(false);
        }
        if mt != MSG_AUTHENTICATE {
            if shutting_down {
                client.mark_close_cause(CONTROL_CLOSE_SHUTDOWN);
                return Err(DispatchError::RefusedShuttingDown);
            }
            self.metrics_sink().inc_ingress_shield("rejected");
            let _ = self
                .send_error_for(client, mt, ERR_CODE_MALFORMED, REASON_INGRESS_SHIELD_BUSY)
                .await;
            client.mark_close_cause(CONTROL_CLOSE_PREAUTH_REJECTED);
            return Err(DispatchError::IngressShieldRejected);
        }
        let Ok(msg) = decode::<Authenticate>(Some(frame)) else {
            return Ok(false); // let handle_authenticate report malformed payload
        };
        if shutting_down {
            client.mark_close_cause(CONTROL_CLOSE_SHUTDOWN);
            if msg
                .client_features
                .iter()
                .any(|f| f == CLIENT_FEATURE_RETRY_HINT)
            {
                let wait = pending_secs + random_seconds(self.reconnect_jitter_seconds());
                let _ = self
                    .write_message(
                        client,
                        MSG_AUTH_RESPONSE,
                        &AuthResponse {
                            reason: restarting_reason(wait),
                            ..Default::default()
                        },
                    )
                    .await;
            }
            return Err(DispatchError::RefusedShuttingDown);
        }
        if !msg.pow_prefix.is_empty() {
            if client.consume_pow_challenge(&msg.pow_prefix, msg.pow_nonce, go_now) {
                self.metrics_sink().inc_ingress_shield("solved");
                return Ok(false);
            }
            self.metrics_sink().inc_ingress_shield("failed");
            let _ = self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: "proof of work rejected".to_string(),
                        ..Default::default()
                    },
                )
                .await;
            client.mark_close_cause(CONTROL_CLOSE_PREAUTH_REJECTED);
            return Err(DispatchError::IngressShieldRejected);
        }
        if !msg.client_features.iter().any(|f| f == CLIENT_FEATURE_POW) {
            self.metrics_sink().inc_ingress_shield("rejected");
            let _ = self
                .write_message(
                    client,
                    MSG_AUTH_RESPONSE,
                    &AuthResponse {
                        reason: REASON_INGRESS_SHIELD_UPDATE.to_string(),
                        ..Default::default()
                    },
                )
                .await;
            client.mark_close_cause(CONTROL_CLOSE_PREAUTH_REJECTED);
            return Err(DispatchError::IngressShieldRejected);
        }
        let difficulty = self.shield_settings().difficulty;
        let challenge = client
            .issue_pow_challenge(difficulty, go_now)
            .map_err(|e| DispatchError::Protocol(e.to_string()))?;
        self.metrics_sink().inc_ingress_shield("challenged");
        self.write_message(client, MSG_POW_CHALLENGE, &challenge)
            .await?;
        Ok(true)
    }

    /// ServerQuery integration read of the ingress shield status.
    pub fn integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
    ) -> Result<IngressShieldStatus, AuthzError> {
        let evaluator = self.role_evaluator()?;
        if !evaluator
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        Ok(self
            .ingress_shield_status(system_time_to_go(SystemTime::now()))
            .to_wire())
    }

    /// ServerQuery integration mutation of the ingress shield override.
    pub async fn set_integration_ingress_shield(
        &self,
        principal: &IntegrationPrincipal,
        request: &IngressShieldSet,
    ) -> Result<IngressShieldStatus, AuthzError> {
        if !request.valid() {
            return Err(AuthzError::RoleInvalid(None));
        }
        let evaluator = self.role_evaluator()?;
        if !evaluator
            .evaluate(principal.user_id(), 0, &Capability::MANAGE_SERVER)
            .allowed
        {
            return Err(AuthzError::RoleForbidden);
        }
        let override_mode = if request.override_mode == "auto" {
            SHIELD_OVERRIDE_NONE
        } else {
            request.override_mode.as_str()
        };
        let state = self
            .set_ingress_shield_override(principal.unique_id(), override_mode)
            .await
            .map_err(|_| AuthzError::RoleInvalid(None))?;
        Ok(state.to_wire())
    }

    /// Handles `MsgIngressShield` from an authenticated control client.
    pub async fn handle_ingress_shield(
        &self,
        client: &Client,
        origin: MessageType,
        frame: &Frame,
    ) -> Result<(), DispatchError> {
        let Ok(request) = decode::<IngressShieldSet>(Some(frame)) else {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "ingress shield override must be on, off or auto",
                )
                .await;
        };
        if !request.override_mode.is_empty() && !request.valid() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_MALFORMED,
                    "ingress shield override must be on, off or auto",
                )
                .await;
        }
        if self.deps.authority.is_none() {
            return self
                .send_error_for(
                    client,
                    origin,
                    ERR_CODE_UNAVAILABLE,
                    "ingress shield management requires roles-v1 authorization",
                )
                .await;
        }
        if let Err(err) = self.require_role_access(client, 0, &Capability::MANAGE_SERVER) {
            return self.send_role_error(client, origin, err).await;
        }
        let state = if request.override_mode.is_empty() {
            self.ingress_shield_status(system_time_to_go(SystemTime::now()))
        } else {
            let override_mode = if request.override_mode == "auto" {
                SHIELD_OVERRIDE_NONE
            } else {
                request.override_mode.as_str()
            };
            match self
                .set_ingress_shield_override(&client.unique_id(), override_mode)
                .await
            {
                Ok(st) => st,
                Err(msg) => {
                    return self
                        .send_error_for(client, origin, ERR_CODE_MALFORMED, &msg)
                        .await;
                }
            }
        };
        self.write_message(client, MSG_INGRESS_SHIELD_RESULT, &state.to_wire())
            .await
    }
}

pub(crate) async fn audit_with_detail(
    store: &std::sync::Arc<dyn crate::deps::AuditStore>,
    actor: &str,
    action: &str,
    target: &str,
    text: &str,
    channels: &[i64],
) {
    let mut detail = noxa_store::AuditDetail::new(0, channels.to_vec());
    detail.text = text.to_string();
    let Ok(encoded) = serde_json::to_string(&detail) else {
        return;
    };
    let _ = tokio::time::timeout(
        Duration::from_secs(5),
        store.audit_scoped(actor, action, target, &encoded, channels),
    )
    .await;
}

/// Default config helper when no explicit config is provided.
#[must_use]
pub fn default_shield_settings() -> IngressShieldSettings {
    Config::default().ingress_shield_settings()
}
