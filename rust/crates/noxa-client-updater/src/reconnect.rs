//! Post-update reconnect state handoff, OS-protected credential envelope codec,
//! reconnect backoff/retry budget, and single-consumption connection restoration
//! (port of `client/update_reconnect.go`).

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::Error;
use crate::handover::{HandoverSignal, IncomingHandoverHooks, IncomingUpdateHandover};
use crate::operation::{CancelToken, TransitionGuard};
use crate::window::unix_now;

/// Environment variable carrying the OS-protected reconnect envelope across restart.
pub const UPDATE_RECONNECT_ENV: &str = "NOXA_UPDATE_RECONNECT";
/// Maximum encoded length of the base64 reconnect envelope (32 KiB).
pub const UPDATE_RECONNECT_MAX_BYTES: usize = 32 * 1024;
/// Maximum byte length of a serialized stream-resume JSON payload.
pub const UPDATE_STREAM_RESUME_MAX_BYTES: usize = 2048;
/// Lifetime of a reconnect handoff envelope (10 minutes).
pub const UPDATE_RECONNECT_TTL: Duration = Duration::from_secs(10 * 60);
/// Error message returned when an unconfirmed handover blocks ordinary reconnect.
pub const WAITING_FOR_PREVIOUS_VERSION_MESSAGE: &str = "waiting for the previous version to close";

/// Client identity carried in the OS-protected reconnect envelope (matches
/// `client/identity.go`'s JSON wire schema).
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct UpdateIdentity {
    pub public_key: String,
    pub private_key: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x25519_public: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub x25519_private: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub name: String,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    pub exported_at: i64,
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub security_counter: u64,
    #[serde(default, skip_serializing_if = "is_zero_i32")]
    pub security_level: i32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub protection: String,
}

impl fmt::Debug for UpdateIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateIdentity")
            .field("public_key", &self.public_key)
            .field("private_key", &redact(&self.private_key))
            .field("x25519_public", &self.x25519_public)
            .field("x25519_private", &redact(&self.x25519_private))
            .field("name", &self.name)
            .field("created_at", &self.created_at)
            .field("exported_at", &self.exported_at)
            .field("security_counter", &self.security_counter)
            .field("security_level", &self.security_level)
            .field("protection", &self.protection)
            .finish()
    }
}

impl UpdateIdentity {
    /// Derives the canonical double-base64 SHA-256 unique ID from the
    /// PEM-encoded Ed25519 `public_key` (matching `auth.UniqueIDFromPublicKey`).
    pub fn unique_id(&self) -> Result<String, Error> {
        let pub_bytes = noxa_devicetrust::load_public_key(&self.public_key)
            .map_err(|_| Error::msg("connection identity is invalid"))?;
        let digest = Sha256::digest(pub_bytes);
        let first = STANDARD.encode(digest);
        Ok(STANDARD.encode(first.as_bytes()))
    }
}

/// Account and server passwords carried in the OS-protected reconnect envelope.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct LoginPasswords {
    pub password: String,
    pub server_password: String,
}

impl fmt::Debug for LoginPasswords {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LoginPasswords")
            .field("password", &redact(&self.password))
            .field("server_password", &redact(&self.server_password))
            .finish()
    }
}

/// Custom resolution/FPS parameters for stream-resume preferences.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateStreamCustom {
    pub width: i32,
    pub height: i32,
    pub fps: i32,
}

/// Screen-share preferences preserved across restart (the new process still
/// opens the normal source picker).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateStreamResume {
    pub surface: String,
    pub preset: String,
    #[serde(default)]
    pub custom: UpdateStreamCustom,
    #[serde(rename = "bitrateCeiling")]
    pub bitrate_ceiling: i32,
    #[serde(rename = "audioMode")]
    pub audio_mode: String,
}

/// OS-protected connection snapshot transferred across an update restart.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct UpdateReconnectEnvelope {
    pub version: i32,
    pub expires: i64,
    /// Tab of the previous version. The Go client does not send it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub tab_id: String,
    pub addr: String,
    pub nickname: String,
    pub display_name: String,
    pub bookmark: String,
    pub channel_id: i64,
    pub identity: UpdateIdentity,
    pub passwords: LoginPasswords,
    pub muted: bool,
    pub deafened: bool,
    pub muted_before_deafen: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<UpdateStreamResume>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub resume_token: String,
    /// Server and account the resume token belongs to. The Go client left it
    /// out; its token is then unused and the password signs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_scope: Option<(String, String)>,
    /// The other signed-in tabs. The Go client ignores them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub others: Vec<UpdateReconnectEnvelope>,
}

impl Drop for UpdateReconnectEnvelope {
    fn drop(&mut self) {
        self.resume_token.zeroize();
        self.identity.zeroize();
        self.passwords.zeroize();
    }
}

impl ZeroizeOnDrop for UpdateReconnectEnvelope {}

impl fmt::Debug for UpdateReconnectEnvelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpdateReconnectEnvelope")
            .field("version", &self.version)
            .field("expires", &self.expires)
            .field("tab_id", &self.tab_id)
            .field("addr", &self.addr)
            .field("nickname", &self.nickname)
            .field("display_name", &self.display_name)
            .field("bookmark", &self.bookmark)
            .field("channel_id", &self.channel_id)
            .field("identity", &self.identity)
            .field("passwords", &self.passwords)
            .field("muted", &self.muted)
            .field("deafened", &self.deafened)
            .field("muted_before_deafen", &self.muted_before_deafen)
            .field("stream", &self.stream)
            .field("resume_token", &redact(&self.resume_token))
            .field("others", &self.others)
            .finish()
    }
}

fn redact(secret: &str) -> &'static str {
    if secret.is_empty() { "" } else { "[REDACTED]" }
}

/// Validates stream-resume preferences against Go's exact allowlists.
#[must_use]
pub fn valid_update_stream(stream: Option<&UpdateStreamResume>) -> bool {
    let Some(s) = stream else {
        return true;
    };
    let surface_ok = matches!(
        s.surface.as_str(),
        "monitor" | "window" | "region" | "studio"
    );
    let preset_ok = matches!(
        s.preset.as_str(),
        "balanced" | "text" | "motion" | "hd" | "hdMotion" | "qhd" | "uhd" | "original" | "custom"
    );
    let audio_ok = matches!(s.audio_mode.as_str(), "none" | "system" | "application");
    let bitrate_ok = matches!(
        s.bitrate_ceiling,
        0 | 2_000_000 | 4_000_000 | 6_000_000 | 8_000_000
    );
    let custom_ok = s.preset != "custom"
        || ((160..=8192).contains(&s.custom.width)
            && (160..=8192).contains(&s.custom.height)
            && matches!(s.custom.fps, 15 | 30 | 60));
    surface_ok && preset_ok && audio_ok && bitrate_ok && custom_ok
}

/// OS secret protection primitive (e.g. Windows DPAPI `CryptProtectData` /
/// `CryptUnprotectData`), abstracted so portable code needs zero `unsafe`.
pub trait SecretProtector: Send + Sync {
    fn protect(&self, plaintext: &[u8]) -> Result<Vec<u8>, Error>;
    fn unprotect(&self, ciphertext: &[u8]) -> Result<Vec<u8>, Error>;
}

/// Serializes, OS-protects, and base64-encodes a reconnect envelope while
/// zeroizing the temporary JSON plaintext buffer on drop (including on panic).
pub fn encode_update_reconnect(
    saved: &UpdateReconnectEnvelope,
    protector: &dyn SecretProtector,
) -> Result<String, Error> {
    let raw = Zeroizing::new(
        serde_json::to_vec(saved).map_err(|e| Error::msg(format!("encode reconnect: {e}")))?,
    );
    let protected = protector.protect(&raw)?;
    let encoded = STANDARD.encode(protected);
    if encoded.len() > UPDATE_RECONNECT_MAX_BYTES {
        return Err(Error::msg("connection handoff is too large"));
    }
    Ok(encoded)
}

/// Decodes, unlocks, validates, and returns a reconnect envelope against `now_unix`.
///
/// Always zeroizes the unlocked JSON plaintext buffer on drop (including on panic).
pub fn decode_update_reconnect(
    encoded: &str,
    now_unix: i64,
    protector: &dyn SecretProtector,
) -> Result<UpdateReconnectEnvelope, Error> {
    if encoded.len() > UPDATE_RECONNECT_MAX_BYTES {
        return Err(Error::msg("invalid connection handoff"));
    }
    let blob = STANDARD
        .decode(encoded)
        .map_err(|_| Error::msg("invalid connection handoff"))?;
    let raw = Zeroizing::new(
        protector
            .unprotect(&blob)
            .map_err(|_| Error::msg("connection handoff cannot be unlocked"))?,
    );
    let mut saved: UpdateReconnectEnvelope = serde_json::from_slice(&raw)
        .map_err(|_| Error::msg("connection handoff is invalid or expired"))?;
    check_envelope(&saved, now_unix)?;
    saved
        .others
        .retain(|other| other.others.is_empty() && check_envelope(other, now_unix).is_ok());
    Ok(saved)
}

fn check_envelope(saved: &UpdateReconnectEnvelope, now_unix: i64) -> Result<(), Error> {
    let max_expires = now_unix.saturating_add(UPDATE_RECONNECT_TTL.as_secs() as i64);
    if saved.version != 1
        || saved.expires < now_unix
        || saved.expires > max_expires
        || saved.addr.is_empty()
        || saved.nickname.is_empty()
        || saved.channel_id < 0
        || !valid_update_stream(saved.stream.as_ref())
    {
        return Err(Error::msg("connection handoff is invalid or expired"));
    }
    saved.identity.unique_id().map(drop)
}

/// Reconnect delay schedule and retry budget for post-update session recovery.
#[derive(Debug, Clone)]
pub struct ReconnectBackoff {
    initial_delay: Duration,
    max_delay: Duration,
    max_attempts: u32,
    max_elapsed: Duration,
    attempts: u32,
    started_at: Option<Instant>,
}

impl Default for ReconnectBackoff {
    fn default() -> Self {
        Self::new(
            Duration::from_millis(500),
            Duration::from_secs(30),
            10,
            Duration::from_secs(120),
        )
    }
}

impl ReconnectBackoff {
    /// Creates a bounded exponential backoff schedule.
    #[must_use]
    pub fn new(
        initial_delay: Duration,
        max_delay: Duration,
        max_attempts: u32,
        max_elapsed: Duration,
    ) -> Self {
        Self {
            initial_delay,
            max_delay,
            max_attempts,
            max_elapsed,
            attempts: 0,
            started_at: None,
        }
    }

    /// Resets attempt counter and elapsed timer.
    pub fn reset(&mut self) {
        self.attempts = 0;
        self.started_at = None;
    }

    /// Number of attempts already consumed.
    #[must_use]
    pub fn attempts(&self) -> u32 {
        self.attempts
    }

    /// Computes the next backoff delay at `now`, or `None` if either the attempt
    /// limit or elapsed budget has been exhausted.
    pub fn next_delay_at(&mut self, now: Instant) -> Option<Duration> {
        let start = *self.started_at.get_or_insert(now);
        if self.attempts >= self.max_attempts {
            return None;
        }
        let elapsed = now.saturating_duration_since(start);
        if elapsed >= self.max_elapsed {
            return None;
        }
        let shift = self.attempts.min(16);
        let factor = 1u32 << shift;
        let delay = self
            .initial_delay
            .saturating_mul(factor)
            .min(self.max_delay);
        let remaining = self.max_elapsed.saturating_sub(elapsed);
        self.attempts += 1;
        Some(delay.min(remaining))
    }

    /// Sleeps for the next backoff delay unless `cancel` fires or budget is exhausted.
    pub async fn wait_next(&mut self, cancel: &CancelToken) -> Result<bool, Error> {
        cancel.check()?;
        let Some(delay) = self.next_delay_at(Instant::now()) else {
            return Ok(false);
        };
        tokio::select! {
            () = tokio::time::sleep(delay) => Ok(true),
            () = cancel.cancelled() => {
                cancel.check()?;
                Err(Error::Cancelled)
            }
        }
    }
}

/// Checks whether ordinary reconnect (which rotates the session resume token)
/// may proceed. Blocks with a non-terminal error while an unconfirmed incoming
/// handover's old process is still alive.
pub fn check_reconnect_allowed(incoming: Option<&IncomingUpdateHandover>) -> Result<(), Error> {
    if let Some(handover) = incoming
        && !handover.settled()
    {
        return Err(Error::msg(WAITING_FOR_PREVIOUS_VERSION_MESSAGE));
    }
    Ok(())
}

/// Privacy audio flags emitted before any restored connection events replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AudioPrivacyState {
    pub muted: bool,
    pub deafened: bool,
    pub muted_before_deafen: bool,
}

/// Result returned by [`ReconnectCoordinator::restore_update_connection`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RestoreConnectionResult {
    pub attempted: bool,
    pub addr: String,
    pub nick: String,
    pub display_name: String,
    pub bookmark: String,
    pub tab_id: Option<String>,
    pub error: Option<String>,
    pub warning: Option<String>,
    pub reconnect: bool,
    pub stream: Option<UpdateStreamResume>,
    pub stream_channel_id: Option<i64>,
}

/// Outcome of a single restored connection attempt executed by [`ReconnectBackend`].
#[derive(Debug, Clone)]
pub struct ConnectOutcome {
    pub tab_id: String,
    pub client_id: String,
    pub connected: bool,
    pub failure: Option<String>,
    pub handover_committed: bool,
}

/// Async callback invoked by a standby login to request silence from old process A
/// before sending `HandoverCommit` to the server.
pub type HandoverBeginFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = bool> + Send>> + Send + Sync>;

/// Backend hooks bridging the portable reconnect coordinator to the client's
/// tab/connection manager.
pub trait ReconnectBackend: Send + Sync {
    /// Captures a snapshot of the currently active connected tab (if any and not
    /// intentionally disconnected). Returns `(envelope, session_id)`.
    fn snapshot_active_connection(&self) -> Option<(UpdateReconnectEnvelope, String)>;
    /// Applies what changed after `saved` was captured, before it is used.
    fn refresh(&self, _saved: &mut UpdateReconnectEnvelope) {}
    /// Returns the number of currently open tabs.
    fn tab_count(&self) -> usize;
    /// Emits `update_connection_restoring` privacy state before connecting.
    fn emit_restoring(&self, privacy: AudioPrivacyState);
    /// Connects using `saved`, invoking `on_handover_begin` (if present) before
    /// sending `HandoverCommit` on a standby server response.
    fn connect<'a>(
        &'a self,
        saved: &'a UpdateReconnectEnvelope,
        on_handover_begin: Option<HandoverBeginFn>,
    ) -> Pin<Box<dyn Future<Output = ConnectOutcome> + Send + 'a>>;
    /// Rejoins `channel_id` on `tab_id`, returning an optional warning string.
    fn join_channel<'a>(
        &'a self,
        tab_id: &'a str,
        channel_id: i64,
    ) -> Pin<Box<dyn Future<Output = Option<String>> + Send + 'a>>;
    /// Reports whether `tab_id` is currently connected right now (rechecked
    /// after async channel join and handover commit instead of reusing a stale
    /// `ConnectOutcome::connected` snapshot).
    fn is_connected(&self, tab_id: &str) -> bool;
    /// Reports whether `tab_id` is still the sole, non-suppressed, unactivated tab.
    fn can_activate_restored_tab(&self, tab_id: &str) -> bool;
    /// Records credentials, bookmark, and saved channel metadata on `tab_id`
    /// before activation ownership is checked so a kept moved handover tab
    /// retains reconnect metadata even when activation fails (matches Go).
    fn record_restored_tab_metadata(&self, _tab_id: &str, _saved: &UpdateReconnectEnvelope) {}
    /// Activates `tab_id` as the selected tab and records its metadata.
    fn activate_restored_tab(
        &self,
        tab_id: &str,
        saved: &UpdateReconnectEnvelope,
        connected: bool,
    ) -> bool;
    /// Closes and removes a temporary tab when restoration is cancelled or fails.
    fn close_tab(&self, tab_id: &str);
    /// Emits `tab_voice_restored` when a voice channel was rejoined cleanly.
    fn emit_voice_restored(&self, tab_id: &str, client_id: &str, channel_id: i64);
    /// Notifies that a kept moved tab disconnected before activation.
    fn emit_disconnected(&self, tab_id: &str);
}

/// Manages capture, stream-preference attachment, and one-shot restoration of
/// the reconnect envelope across update restarts.
pub struct ReconnectCoordinator {
    state: Mutex<ReconnectInner>,
    started_after_update: bool,
}

struct ReconnectInner {
    launch_envelope: Option<String>,
    prepared_envelope: Option<String>,
    prepared_session_id: Option<String>,
    prepared_resume_token: Option<Zeroizing<String>>,
    consumed: bool,
}

impl ReconnectCoordinator {
    /// Captures the incoming `NOXA_UPDATE_RECONNECT` value once at launch.
    ///
    /// Note: this constructor only stores the supplied string; the host must
    /// remove `NOXA_UPDATE_RECONNECT` from its process environment before
    /// spawning unrelated child processes (such as WebView helpers). The
    /// updater's own successor launches always filter it out explicitly.
    #[must_use]
    pub fn new(launch_envelope: Option<String>, started_after_update: bool) -> Self {
        Self {
            state: Mutex::new(ReconnectInner {
                launch_envelope: launch_envelope.filter(|s| !s.is_empty()),
                prepared_envelope: None,
                prepared_session_id: None,
                prepared_resume_token: None,
                consumed: false,
            }),
            started_after_update,
        }
    }

    /// Captures the currently connected active tab into an OS-protected
    /// reconnect envelope while checking `operation.is_running()` under the
    /// reconnect state lock, preventing races with `apply_and_restart`.
    pub fn prepare_update_reconnect_with_operation(
        &self,
        operation: &crate::operation::UpdateOperation,
        muted: bool,
        deafened: bool,
        muted_before_deafen: bool,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
    ) -> Result<(), Error> {
        self.prepare_update_reconnect_checked(
            || operation.is_running(),
            muted,
            deafened,
            muted_before_deafen,
            backend,
            protector,
        )
    }

    /// Captures the currently connected active tab into an OS-protected
    /// reconnect envelope for the next restart/handover.
    ///
    /// Prefer [`Self::prepare_update_reconnect_with_operation`] (or
    /// `UpdaterEngine::prepare_update_reconnect`) when concurrent restart calls
    /// are possible.
    pub fn prepare_update_reconnect(
        &self,
        is_update_running: bool,
        muted: bool,
        deafened: bool,
        muted_before_deafen: bool,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
    ) -> Result<(), Error> {
        self.prepare_update_reconnect_checked(
            || is_update_running,
            muted,
            deafened,
            muted_before_deafen,
            backend,
            protector,
        )
    }

    fn prepare_update_reconnect_checked(
        &self,
        is_update_running: impl FnOnce() -> bool,
        muted: bool,
        deafened: bool,
        muted_before_deafen: bool,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
    ) -> Result<(), Error> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if is_update_running() {
            return Err(Error::OperationBusy(
                "an update is already processing".into(),
            ));
        }
        guard.prepared_envelope = None;
        guard.prepared_session_id = None;
        guard.prepared_resume_token = None;

        let Some((mut snapshot, session_id)) = backend.snapshot_active_connection() else {
            // Chained update before successor consumed the prior handoff.
            if self.started_after_update && !guard.consumed {
                guard.prepared_envelope = guard.launch_envelope.clone();
            }
            return Ok(());
        };
        snapshot.version = 1;
        if snapshot.expires == 0 {
            snapshot.expires = unix_now().saturating_add(UPDATE_RECONNECT_TTL.as_secs() as i64);
        }
        // The snapshot knows the audio of its own tab. In doubt it is muted.
        snapshot.deafened |= deafened;
        snapshot.muted |= muted || snapshot.deafened;
        snapshot.muted_before_deafen |= muted_before_deafen;
        for other in &mut snapshot.others {
            other.version = 1;
            other.expires = snapshot.expires;
        }

        let mut encoded = encode_update_reconnect(&snapshot, protector);
        // shortcut: about 25 tabs fit into an environment variable, the rest
        // must be opened again; use a protected file if somebody needs more.
        while encoded.is_err() && snapshot.others.pop().is_some() {
            encoded = encode_update_reconnect(&snapshot, protector);
        }
        let encoded = encoded
            .map_err(|e| Error::msg(format!("Cannot preserve the connection for restart: {e}")))?;
        let resume_token = std::mem::take(&mut snapshot.resume_token);
        guard.prepared_envelope = Some(encoded);
        guard.prepared_session_id = Some(session_id);
        guard.prepared_resume_token =
            (!resume_token.is_empty()).then(|| Zeroizing::new(resume_token));
        Ok(())
    }

    /// Attaches validated screen-share resume preferences to a prepared envelope
    /// while checking `operation.is_running()` under the reconnect state lock.
    pub fn prepare_update_stream_resume_with_operation(
        &self,
        operation: &crate::operation::UpdateOperation,
        raw_json: &str,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
    ) -> Result<(), Error> {
        self.prepare_update_stream_resume_checked(
            || operation.is_running(),
            raw_json,
            backend,
            protector,
        )
    }

    /// Attaches validated screen-share resume preferences to a prepared envelope.
    pub fn prepare_update_stream_resume(
        &self,
        is_update_running: bool,
        raw_json: &str,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
    ) -> Result<(), Error> {
        self.prepare_update_stream_resume_checked(
            || is_update_running,
            raw_json,
            backend,
            protector,
        )
    }

    fn prepare_update_stream_resume_checked(
        &self,
        is_update_running: impl FnOnce() -> bool,
        raw_json: &str,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
    ) -> Result<(), Error> {
        if raw_json.len() > UPDATE_STREAM_RESUME_MAX_BYTES {
            return Err(Error::msg("invalid stream settings"));
        }
        let stream: UpdateStreamResume =
            serde_json::from_str(raw_json).map_err(|_| Error::msg("invalid stream settings"))?;
        if !valid_update_stream(Some(&stream)) {
            return Err(Error::msg("invalid stream settings"));
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if is_update_running() {
            return Ok(());
        }
        let Some(existing) = guard.prepared_envelope.as_deref() else {
            return Ok(());
        };
        let mut saved = decode_update_reconnect(existing, unix_now(), protector)
            .map_err(|_| Error::msg("cannot preserve stream settings"))?;
        let Some((current, _)) = backend.snapshot_active_connection() else {
            return Ok(());
        };
        if saved.addr != current.addr
            || saved.channel_id != current.channel_id
            || saved.identity.public_key != current.identity.public_key
        {
            return Ok(());
        }
        saved.stream = Some(stream);
        let encoded = encode_update_reconnect(&saved, protector)
            .map_err(|_| Error::msg("cannot preserve stream settings"))?;
        guard.prepared_envelope = Some(encoded);
        Ok(())
    }

    /// Whether a session waits for the next start.
    #[must_use]
    pub fn has_prepared(&self) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.prepared_envelope.is_some()
    }

    /// Consumes the prepared restart handoff tuple `(envelope, session_id, resume_token)`.
    pub fn take_prepared(&self) -> (Option<String>, Option<String>, Option<Zeroizing<String>>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (
            guard.prepared_envelope.take(),
            guard.prepared_session_id.take(),
            guard.prepared_resume_token.take(),
        )
    }

    /// Consumes the incoming launch envelope at most once and restores the
    /// session, coordinating with an active [`IncomingUpdateHandover`] if present.
    pub async fn restore_update_connection(
        &self,
        transition: &TransitionGuard,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
        incoming_handover: Option<Arc<IncomingUpdateHandover>>,
        handover_hooks: Option<Arc<dyn IncomingHandoverHooks>>,
    ) -> RestoreConnectionResult {
        let (result, owner) = self
            .restore_once(
                transition,
                backend,
                protector,
                incoming_handover.clone(),
                handover_hooks.clone(),
            )
            .await;
        // Only the call that owned the restoration may abandon an uncommitted handover.
        if owner && let (Some(h), Some(hooks)) = (incoming_handover, handover_hooks) {
            h.abandon(&*hooks).await;
        }
        result
    }

    async fn restore_once(
        &self,
        transition: &TransitionGuard,
        backend: &dyn ReconnectBackend,
        protector: &dyn SecretProtector,
        incoming_handover: Option<Arc<IncomingUpdateHandover>>,
        handover_hooks: Option<Arc<dyn IncomingHandoverHooks>>,
    ) -> (RestoreConnectionResult, bool) {
        let encoded = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.consumed || transition.is_startup_pending() {
                return (
                    RestoreConnectionResult {
                        attempted: false,
                        ..Default::default()
                    },
                    false,
                );
            }
            guard.consumed = true;
            guard.launch_envelope.take()
        };

        if !self.started_after_update {
            return (
                RestoreConnectionResult {
                    attempted: false,
                    ..Default::default()
                },
                true,
            );
        }
        let Some(encoded) = encoded else {
            return (
                RestoreConnectionResult {
                    attempted: false,
                    ..Default::default()
                },
                true,
            );
        };

        let mut saved = match decode_update_reconnect(&encoded, unix_now(), protector) {
            Ok(s) => s,
            Err(err) => {
                return (
                    RestoreConnectionResult {
                        attempted: true,
                        error: Some(err.to_string()),
                        ..Default::default()
                    },
                    true,
                );
            }
        };

        backend.refresh(&mut saved);
        let res =
            restore_connection_from_envelope(&saved, backend, incoming_handover, handover_hooks)
                .await;
        (res, true)
    }
}

/// Restores a session from a validated [`UpdateReconnectEnvelope`].
pub async fn restore_connection_from_envelope(
    saved: &UpdateReconnectEnvelope,
    backend: &dyn ReconnectBackend,
    incoming_handover: Option<Arc<IncomingUpdateHandover>>,
    handover_hooks: Option<Arc<dyn IncomingHandoverHooks>>,
) -> RestoreConnectionResult {
    let mut result = RestoreConnectionResult {
        attempted: true,
        addr: saved.addr.clone(),
        nick: saved.nickname.clone(),
        display_name: saved.display_name.clone(),
        bookmark: saved.bookmark.clone(),
        ..Default::default()
    };

    // A user who already connected manually owns the new process.
    if backend.tab_count() > 0 {
        return result;
    }

    // Privacy flags always precede any connection/replay events.
    backend.emit_restoring(AudioPrivacyState {
        muted: saved.muted,
        deafened: saved.deafened,
        muted_before_deafen: saved.muted_before_deafen,
    });

    let handover_begin: Option<HandoverBeginFn> = incoming_handover.as_ref().map(|h| {
        let h = Arc::clone(h);
        Arc::new(move || {
            let h = Arc::clone(&h);
            Box::pin(async move { h.signal(HandoverSignal::Committing).await.is_ok() })
                as Pin<Box<dyn Future<Output = bool> + Send>>
        }) as HandoverBeginFn
    });

    let outcome = backend.connect(saved, handover_begin).await;
    let moved = incoming_handover.is_some() && outcome.handover_committed;

    if let Some(failure) = &outcome.failure
        && !moved
    {
        backend.close_tab(&outcome.tab_id);
        result.error = Some(failure.clone());
        return result;
    }

    // Record saved credentials, bookmark, and channel metadata before checking
    // activation ownership so kept moved handover tabs retain reconnect metadata.
    backend.record_restored_tab_metadata(&outcome.tab_id, saved);

    if !backend.can_activate_restored_tab(&outcome.tab_id) {
        if moved {
            if let (Some(h), Some(hooks)) = (&incoming_handover, &handover_hooks) {
                h.commit(Arc::clone(hooks)).await;
            }
            if !backend.is_connected(&outcome.tab_id) {
                backend.emit_disconnected(&outcome.tab_id);
            }
        } else {
            backend.close_tab(&outcome.tab_id);
        }
        result.error = Some("connection restoration was cancelled".into());
        return result;
    }

    if saved.channel_id > 0 && outcome.failure.is_none() {
        result.warning = backend
            .join_channel(&outcome.tab_id, saved.channel_id)
            .await;
    }

    let connected_now = backend.is_connected(&outcome.tab_id);
    if (!connected_now && !moved) || !backend.can_activate_restored_tab(&outcome.tab_id) {
        if moved {
            if let (Some(h), Some(hooks)) = (&incoming_handover, &handover_hooks) {
                h.commit(Arc::clone(hooks)).await;
            }
            if !backend.is_connected(&outcome.tab_id) {
                backend.emit_disconnected(&outcome.tab_id);
            }
        } else {
            backend.close_tab(&outcome.tab_id);
        }
        result.error = Some("connection restoration was cancelled".into());
        return result;
    }

    if !backend.activate_restored_tab(&outcome.tab_id, saved, connected_now) {
        if moved {
            if let (Some(h), Some(hooks)) = (&incoming_handover, &handover_hooks) {
                h.commit(Arc::clone(hooks)).await;
            }
            if !backend.is_connected(&outcome.tab_id) {
                backend.emit_disconnected(&outcome.tab_id);
            }
        } else {
            backend.close_tab(&outcome.tab_id);
        }
        result.error = Some("connection restoration was cancelled".into());
        return result;
    }

    if moved && let (Some(h), Some(hooks)) = (&incoming_handover, &handover_hooks) {
        h.commit(Arc::clone(hooks)).await;
    }

    if !backend.is_connected(&outcome.tab_id) {
        result.warning = Some("connection lost while restoring; reconnecting".into());
        result.reconnect = true;
        result.tab_id = Some(outcome.tab_id);
        return result;
    }

    if saved.channel_id > 0 && result.warning.is_none() {
        backend.emit_voice_restored(&outcome.tab_id, &outcome.client_id, saved.channel_id);
    }
    result.tab_id = Some(outcome.tab_id);
    if saved.stream.is_some() && saved.channel_id > 0 && result.warning.is_none() {
        result.stream = saved.stream.clone();
        result.stream_channel_id = Some(saved.channel_id);
    }
    result
}

fn is_zero_i64(v: &i64) -> bool {
    *v == 0
}
fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}
fn is_zero_i32(v: &i32) -> bool {
    *v == 0
}
