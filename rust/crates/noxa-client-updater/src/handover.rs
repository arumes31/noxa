//! Live session handover protocol (handover-v1) between the running client
//! (process A) and its verified replacement (process B) before A exits
//! (port of `client/updater_handover*.go`).

use std::future::Future;
use std::io;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, mpsc, oneshot, watch};

use crate::Error;
use crate::cleanup::{canonical_executable, capture_update_backup, finish_update_backup_cleanup};
use crate::operation::CancelToken;
use crate::recovery::{
    ProcessLauncher, RecoveryManager, hash_update_executable, spawn_child_exit_watcher,
};
use crate::startup::{
    UPDATE_READY_ADDRESS_ENV, UPDATE_READY_IO_TIMEOUT, UPDATE_READY_NONCE_ENV, UpdateReadiness,
    confirm_update_readiness, parse_readiness_endpoint, update_child_environment,
};

/// Environment variable carrying the handover-v1 JSON config from A to B.
pub const UPDATE_HANDOVER_ENV: &str = "NOXA_UPDATE_HANDOVER";
/// Maximum byte length accepted for `NOXA_UPDATE_HANDOVER`.
pub const UPDATE_HANDOVER_MAX_BYTES: usize = 4096;
/// Default wait for standby commit after B confirms readiness (server drops standby at 20s).
pub const DEFAULT_HANDOVER_WAIT: Duration = Duration::from_secs(30);
/// Default wait for old process A to exit before B cleans up A's executable.
pub const DEFAULT_HANDOVER_CLEANUP_TIMEOUT: Duration = Duration::from_secs(90);
/// Maximum number of concurrent loopback TCP handover signal connections.
const MAX_HANDOVER_CONNS: usize = 16;

/// Handover-v1 signals sent from replacement process B to old process A.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum HandoverSignal {
    /// A silences microphone/playback and defers disconnect; B commits on server.
    Committing = 1,
    /// Server moved the session to B; A quits, B shows its window.
    Committed = 2,
    /// B could not commit; A restores audio and falls back to restart.
    Abandoned = 3,
}

impl HandoverSignal {
    #[must_use]
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            1 => Some(Self::Committing),
            2 => Some(Self::Committed),
            3 => Some(Self::Abandoned),
            _ => None,
        }
    }
}

/// Non-secret handover metadata passed from A to B in `NOXA_UPDATE_HANDOVER`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateHandoverConfig {
    pub version: i32,
    pub previous: String,
    pub old_hash: String,
    #[serde(default)]
    pub new_hash: String,
    pub browser_args: String,
}

impl UpdateHandoverConfig {
    /// Decodes the 32-byte SHA-256 hash of A's previous executable.
    #[must_use]
    pub fn old_hash_bytes(&self) -> Option<[u8; 32]> {
        let raw = hex::decode(&self.old_hash).ok()?;
        raw.try_into().ok()
    }

    /// Decodes the 32-byte SHA-256 hash of the verified replacement executable.
    #[must_use]
    pub fn new_hash_bytes(&self) -> Option<[u8; 32]> {
        let raw = hex::decode(&self.new_hash).ok()?;
        raw.try_into().ok()
    }
}

/// Future that resolves when the parent process exits during a handover.
pub type ParentWatchFuture = Pin<Box<dyn Future<Output = Result<(), Error>> + Send>>;

/// Platform-specific hooks required for seamless handover (hidden window,
/// foreground activation, WebView browser-arg matching, and parent-exit wait).
///
/// Windows Win32 code plugs into this trait without requiring `unsafe` in
/// portable code.
pub trait HandoverPlatform: Send + Sync {
    /// Reports whether this platform supports live handover.
    fn is_supported(&self) -> bool;
    /// Returns browser/WebView launch arguments that must match between A and B.
    fn browser_arguments(&self) -> String {
        String::new()
    }
    /// Grants foreground-window permission to replacement PID `pid`.
    fn allow_foreground(&self, _pid: u64) {}
    /// Returns a future that resolves once parent process A has exited.
    fn watch_parent(&self) -> Option<ParentWatchFuture> {
        None
    }
}

/// Portable default platform implementation where live handover is disabled
/// (matches `client/updater_handover_other.go`).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedHandoverPlatform;

impl HandoverPlatform for UnsupportedHandoverPlatform {
    fn is_supported(&self) -> bool {
        false
    }
}

/// Defers the `"disconnected"` event of the single session being handed over
/// while B commits; replays it if handover is abandoned or drops it if moved.
#[derive(Debug, Default)]
pub struct HandoverSilence {
    state: Mutex<SilenceState>,
}

#[derive(Debug, Default)]
struct SilenceState {
    target_session: Option<String>,
    deferred: bool,
}

impl HandoverSilence {
    /// Creates an inactive silence guard.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts deferring disconnects for `session_id`.
    pub fn begin(&self, session_id: impl Into<String>) {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        s.target_session = Some(session_id.into());
        s.deferred = false;
    }

    /// Returns `true` and records a deferred disconnect if `session_id` is the
    /// currently silenced handover session. Other sessions are unaffected.
    #[must_use]
    pub fn defer_disconnect(&self, session_id: &str) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if s.target_session.as_deref() == Some(session_id) {
            s.deferred = true;
            return true;
        }
        false
    }

    /// Ends silence. When `replay` is `true` and a disconnect was deferred,
    /// returns `Some(session_id)` so the caller can replay `"disconnected"`.
    #[must_use]
    pub fn end(&self, replay: bool) -> Option<String> {
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let target = s.target_session.take();
        let deferred = s.deferred;
        s.deferred = false;
        if replay && deferred { target } else { None }
    }
}

/// Outcome of attempting a live handover from A to B.
#[derive(Debug)]
pub struct HandoverLaunchOutcome {
    /// `true` if the server moved the session to B and A should quit cleanly.
    pub moved: bool,
    /// `true` if A may safely fall back to the normal restart path.
    /// `false` when B moved the session OR when B could not be stopped safely.
    pub fallback: bool,
    /// Cause if `moved == false`.
    pub error: Option<Error>,
}

/// Launches verified replacement B beside A, waits for readiness, and serves
/// handover-v1 signals until commit, abandon, exit, or timeout.
#[allow(clippy::too_many_arguments)]
pub async fn launch_handover_client<F>(
    recovery: &RecoveryManager,
    exe: &Path,
    base_env: &[(String, String)],
    launcher: &dyn ProcessLauncher,
    platform: &dyn HandoverPlatform,
    startup_timeout: Duration,
    handover_wait: Duration,
    on_committing: F,
) -> HandoverLaunchOutcome
where
    F: FnMut(u64) + Send,
{
    let mut pending_guard = match recovery.try_lock_pending() {
        Ok(guard) => guard,
        Err(err) => {
            return HandoverLaunchOutcome {
                moved: false,
                fallback: false,
                error: Some(err),
            };
        }
    };
    let Some(pending) = pending_guard.clone() else {
        return HandoverLaunchOutcome {
            moved: false,
            fallback: true,
            error: Some(Error::msg("no verified update is waiting to restart")),
        };
    };
    if pending.handoff {
        return HandoverLaunchOutcome {
            moved: false,
            fallback: true,
            error: Some(Error::msg("no verified update is waiting to restart")),
        };
    }
    let resolved = match canonical_executable(exe) {
        Ok(p) => p,
        Err(e) => {
            return HandoverLaunchOutcome {
                moved: false,
                fallback: true,
                error: Some(Error::Io(e)),
            };
        }
    };
    let resolved_target = match canonical_executable(&pending.target) {
        Ok(p) if p == resolved => p,
        _ => {
            return HandoverLaunchOutcome {
                moved: false,
                fallback: true,
                error: Some(Error::msg("no verified update is waiting to restart")),
            };
        }
    };
    if hash_update_executable(&resolved_target).ok() != Some(pending.new_hash) {
        return HandoverLaunchOutcome {
            moved: false,
            fallback: true,
            error: Some(Error::msg(
                "the installed update changed; refusing to launch it",
            )),
        };
    }

    let readiness = match UpdateReadiness::bind().await {
        Ok(r) => r,
        Err(e) => {
            return HandoverLaunchOutcome {
                moved: false,
                fallback: true,
                error: Some(e),
            };
        }
    };

    let cfg = UpdateHandoverConfig {
        version: 1,
        previous: pending.previous.to_string_lossy().into_owned(),
        old_hash: hex::encode(pending.old_hash),
        new_hash: hex::encode(pending.new_hash),
        browser_args: platform.browser_arguments(),
    };
    let cfg_json = match serde_json::to_string(&cfg) {
        Ok(j) => j,
        Err(e) => {
            return HandoverLaunchOutcome {
                moved: false,
                fallback: true,
                error: Some(Error::msg(format!("encode handover config: {e}"))),
            };
        }
    };

    let mut env = update_child_environment(base_env, &readiness.address(), readiness.nonce());
    env.push((UPDATE_HANDOVER_ENV.to_owned(), cfg_json));

    let child = match launcher.spawn(&pending.target, &env) {
        Ok(c) => c,
        Err(e) => {
            return HandoverLaunchOutcome {
                moved: false,
                fallback: true,
                error: Some(e),
            };
        }
    };

    let watcher = spawn_child_exit_watcher(child);
    let child_pid = watcher.pid;
    let mut exited_rx = watcher.exit_rx;
    let stop_tx = watcher.stop_tx;

    let stop_child = |stop_tx: crate::recovery::StopChildTx, cause: Error| async move {
        let (reply_tx, reply_rx) = oneshot::channel();
        if stop_tx.send(reply_tx).is_ok()
            && let Ok(Err((stop_err, unstopped))) = reply_rx.await
        {
            recovery.retain_unstopped_child(unstopped);
            return HandoverLaunchOutcome {
                moved: false,
                fallback: false,
                error: Some(Error::msg(format!(
                    "{cause}; could not stop the replacement: {stop_err}"
                ))),
            };
        }
        HandoverLaunchOutcome {
            moved: false,
            fallback: true,
            error: Some(cause),
        }
    };

    // Wait for B's startup readiness confirmation first.
    let startup_cancel = CancelToken::with_timeout(startup_timeout);
    let ready_result = tokio::select! {
        res = &mut exited_rx => {
            let detail = match res {
                Ok(Ok(code)) => format!("exit status {code}"),
                Ok(Err(e)) => e.to_string(),
                Err(_) => "exited".to_owned(),
            };
            Err(Error::msg(format!("updated app exited before startup completed: {detail}")))
        }
        res = readiness.wait(&startup_cancel, child_pid) => {
            res.map_err(|e| Error::msg(format!("updated app did not confirm startup: {e}")))
        }
    };
    if let Err(cause) = ready_result {
        return stop_child(stop_tx, cause).await;
    }

    // Serve handover signals until commit, abandon, exit, or timeout.
    let handover_cancel = CancelToken::with_timeout(handover_wait);
    let moved = serve_update_handover(
        &handover_cancel,
        &readiness,
        child_pid,
        Some(exited_rx),
        on_committing,
    )
    .await;
    if moved {
        *pending_guard = None;
        return HandoverLaunchOutcome {
            moved: true,
            fallback: false,
            error: None,
        };
    }

    stop_child(
        stop_tx,
        Error::msg("the updated app did not take over the session"),
    )
    .await
}

struct IncomingSignal {
    kind: HandoverSignal,
    handled: oneshot::Sender<()>,
    ack_done: oneshot::Receiver<()>,
}

/// Process A's side of handover-v1: accepts authenticated 41-byte signals from
/// `child_pid` until a final signal (`Committed`/`Abandoned`), child exit, or
/// cancellation/timeout.
///
/// Crucially, `on_committing` is invoked synchronously before sending the `1u8`
/// ack to B, guaranteeing A is silent before B commits on the server, and on
/// final signals (`Committed`/`Abandoned`) this function awaits ACK write
/// completion before returning so A never quits or kills B before B receives
/// its ACK.
pub async fn serve_update_handover<F>(
    cancel: &CancelToken,
    readiness: &UpdateReadiness,
    child_pid: u64,
    mut exited: Option<oneshot::Receiver<io::Result<i32>>>,
    mut on_committing: F,
) -> bool
where
    F: FnMut(u64),
{
    let nonce = readiness.nonce_bytes();
    let (sig_tx, mut sig_rx) = mpsc::channel::<IncomingSignal>(4);
    let (done_tx, done_rx) = watch::channel(false);
    let conn_limit = Arc::new(Semaphore::new(MAX_HANDOVER_CONNS));

    // Drive a bounded accept loop concurrently with the signal state machine.
    // Transient accept errors are retried instead of cancelling the state machine.
    let mut accept_done_rx = done_rx.clone();
    let accept_loop = async {
        loop {
            if *accept_done_rx.borrow() || cancel.is_cancelled() {
                break;
            }
            let permit = tokio::select! {
                res = Arc::clone(&conn_limit).acquire_owned() => match res {
                    Ok(p) => p,
                    Err(_) => break,
                },
                _ = accept_done_rx.changed() => break,
                () = cancel.cancelled() => break,
            };
            let accept_res = tokio::select! {
                res = readiness.listener().accept() => res,
                _ = accept_done_rx.changed() => break,
                () = cancel.cancelled() => break,
            };
            let (mut stream, _) = match accept_res {
                Ok(pair) => pair,
                Err(err) => {
                    drop(permit);
                    tracing::debug!(error = %err, "update handover: transient accept error");
                    tokio::select! {
                        () = tokio::time::sleep(Duration::from_millis(25)) => {}
                        _ = accept_done_rx.changed() => break,
                        () = cancel.cancelled() => break,
                    }
                    continue;
                }
            };
            let sig_tx = sig_tx.clone();
            let cancel = cancel.clone();
            let mut conn_done_rx = done_rx.clone();
            tokio::spawn(async move {
                let _permit = permit;
                handle_handover_conn(
                    &mut stream,
                    &nonce,
                    child_pid,
                    &sig_tx,
                    &cancel,
                    &mut conn_done_rx,
                )
                .await;
            });
        }
    };

    let state_machine = async {
        let mut committing = false;
        loop {
            let next = tokio::select! {
                () = cancel.cancelled() => return false,
                _ = async {
                    if let Some(rx) = exited.as_mut() {
                        let _ = rx.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => return false,
                sig = sig_rx.recv() => match sig {
                    Some(s) => s,
                    None => return false,
                },
            };

            let (moved, is_final) = match next.kind {
                HandoverSignal::Committing => {
                    if !committing {
                        committing = true;
                        on_committing(child_pid);
                    }
                    (false, false)
                }
                HandoverSignal::Committed => (true, true),
                HandoverSignal::Abandoned => (false, true),
            };
            let _ = next.handled.send(());
            if is_final {
                let _ = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, next.ack_done).await;
                return moved;
            }
        }
    };

    let moved = tokio::select! {
        res = state_machine => res,
        () = async {
            accept_loop.await;
            std::future::pending::<()>().await
        } => unreachable!(),
    };
    let _ = done_tx.send(true);
    moved
}

async fn handle_handover_conn(
    stream: &mut TcpStream,
    nonce: &[u8; 32],
    child_pid: u64,
    sig_tx: &mpsc::Sender<IncomingSignal>,
    cancel: &CancelToken,
    done_rx: &mut watch::Receiver<bool>,
) {
    let mut message = [0u8; 41];
    let read_res = tokio::select! {
        res = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.read_exact(&mut message)) => res,
        () = cancel.cancelled() => return,
    };
    if !matches!(read_res, Ok(Ok(_))) {
        let _ = stream.shutdown().await;
        return;
    }
    let nonce_ok = bool::from(message[..32].ct_eq(nonce));
    let pid_ok = u64::from_be_bytes(message[32..40].try_into().expect("8 bytes")) == child_pid;
    let Some(kind) = HandoverSignal::from_byte(message[40]) else {
        let _ = stream.shutdown().await;
        return;
    };
    if !nonce_ok || !pid_ok {
        let _ = stream.shutdown().await;
        return;
    }

    let (handled_tx, handled_rx) = oneshot::channel();
    let (ack_done_tx, ack_done_rx) = oneshot::channel();
    let sent = tokio::select! {
        res = sig_tx.send(IncomingSignal { kind, handled: handled_tx, ack_done: ack_done_rx }) => res.is_ok(),
        _ = done_rx.changed() => false,
        () = cancel.cancelled() => false,
    };
    if !sent {
        let _ = stream.shutdown().await;
        return;
    }
    if handled_rx.await.is_err() {
        let _ = stream.shutdown().await;
        return;
    }
    let _ = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.write_all(&[1u8])).await;
    let _ = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.flush()).await;
    let _ = stream.shutdown().await;
    let _ = ack_done_tx.send(());
}

/// Process B's side of handover-v1: sends one authenticated signal to A and
/// waits for A's 1-byte acknowledgement.
pub async fn send_update_handover_signal(
    address: &str,
    nonce: &str,
    process_id: u64,
    kind: HandoverSignal,
) -> Result<(), Error> {
    let (addr, challenge) = parse_readiness_endpoint(
        address,
        nonce,
        process_id,
        "invalid update handover channel",
    )?;
    let mut stream = tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, TcpStream::connect(addr))
        .await
        .map_err(|_| Error::msg("handover signal connect timed out"))??;

    let mut message = [0u8; 41];
    message[..32].copy_from_slice(&challenge);
    message[32..40].copy_from_slice(&process_id.to_be_bytes());
    message[40] = kind as u8;

    tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.write_all(&message))
        .await
        .map_err(|_| Error::msg("handover signal write timed out"))??;
    let mut ack = [0u8; 1];
    tokio::time::timeout(UPDATE_READY_IO_TIMEOUT, stream.read_exact(&mut ack))
        .await
        .map_err(|_| Error::msg("handover signal ack timed out"))??;
    if ack[0] != 1 {
        return Err(Error::msg("update handover signal was rejected"));
    }
    Ok(())
}

/// Answers a live handover this build does not take over and reports whether
/// the caller must exit.
///
/// The Go client (process A) starts its replacement beside itself and expects
/// readiness first, then a handover signal within 30 seconds; without one it
/// stops the replacement. `Abandoned` makes it fall back at once to its normal
/// restart, which starts this executable again after A has closed. Readiness
/// must come first: A would treat the exit of an unconfirmed process as a failed
/// update. When A does not answer it is gone, so the caller starts normally.
pub async fn decline_incoming_handover<F>(mut getenv: F, process_id: u64) -> bool
where
    F: FnMut(&str) -> Option<String>,
{
    let mut var = |name: &str| getenv(name).unwrap_or_default();
    let (config, address, nonce) = (
        var(UPDATE_HANDOVER_ENV),
        var(UPDATE_READY_ADDRESS_ENV),
        var(UPDATE_READY_NONCE_ENV),
    );
    if config.is_empty() || address.is_empty() || nonce.is_empty() {
        return false;
    }
    if let Err(err) = confirm_update_readiness(&address, &nonce, process_id).await {
        tracing::warn!(error = %err, "update handover: readiness was not accepted");
        return false;
    }
    for _ in 0..3 {
        match send_update_handover_signal(&address, &nonce, process_id, HandoverSignal::Abandoned)
            .await
        {
            Ok(()) => return true,
            Err(err) => tracing::warn!(error = %err, "update handover: abandon signal failed"),
        }
    }
    false
}

/// Callbacks invoked by [`IncomingUpdateHandover`] in replacement process B.
pub trait IncomingHandoverHooks: Send + Sync {
    /// Shows B's hidden window (restoring window placement first).
    fn show_window(&self);
    /// Quits B when handover is abandoned while A is still alive.
    fn quit(&self);
    /// Reports whether B is currently quitting.
    fn is_quitting(&self) -> bool;
    /// Re-registers global hotkeys after A exits.
    fn register_hotkeys(&self) {}
    /// Returns the running executable path of B for post-exit backup cleanup.
    fn current_executable(&self) -> Option<std::path::PathBuf> {
        std::env::current_exe().ok()
    }
}

/// State held by replacement process B when launched to take over A's session.
pub struct IncomingUpdateHandover {
    config: UpdateHandoverConfig,
    address: String,
    nonce: String,
    process_id: u64,
    finalized: AtomicBool,
    shown: AtomicBool,
    confirmed: AtomicBool,
    hotkeys_registered: AtomicBool,
    parent_gone_tx: watch::Sender<bool>,
    parent_gone_rx: watch::Receiver<bool>,
    cleanup_timeout: Duration,
}

impl IncomingUpdateHandover {
    /// Parses `NOXA_UPDATE_HANDOVER` + readiness env variables at startup.
    ///
    /// Returns `None` on normal launch, unsupported platform, malformed JSON,
    /// wrong version, oversized payload, or invalid `old_hash`.
    #[must_use]
    pub fn load_from_env<F>(
        mut getenv: F,
        after_update: bool,
        platform_supported: bool,
        process_id: u64,
    ) -> Option<Arc<Self>>
    where
        F: FnMut(&str) -> Option<String>,
    {
        let raw = getenv(UPDATE_HANDOVER_ENV).unwrap_or_default();
        if raw.is_empty()
            || !after_update
            || !platform_supported
            || raw.len() > UPDATE_HANDOVER_MAX_BYTES
        {
            return None;
        }
        let config: UpdateHandoverConfig = match serde_json::from_str(&raw) {
            Ok(c) => c,
            Err(_) => {
                tracing::warn!("update handover: invalid configuration; starting normally");
                return None;
            }
        };
        if config.version != 1 || config.old_hash_bytes().is_none() {
            return None;
        }
        let address = getenv(UPDATE_READY_ADDRESS_ENV).unwrap_or_default();
        let nonce = getenv(UPDATE_READY_NONCE_ENV).unwrap_or_default();
        Some(Arc::new(Self::new(config, address, nonce, process_id)))
    }

    /// Creates an incoming handover instance directly (useful for unit tests).
    #[must_use]
    pub fn new(
        config: UpdateHandoverConfig,
        address: String,
        nonce: String,
        process_id: u64,
    ) -> Self {
        let (parent_gone_tx, parent_gone_rx) = watch::channel(false);
        Self {
            config,
            address,
            nonce,
            process_id,
            finalized: AtomicBool::new(false),
            shown: AtomicBool::new(false),
            confirmed: AtomicBool::new(false),
            hotkeys_registered: AtomicBool::new(false),
            parent_gone_tx,
            parent_gone_rx,
            cleanup_timeout: DEFAULT_HANDOVER_CLEANUP_TIMEOUT,
        }
    }

    /// Overrides the cleanup wait timeout (for tests).
    pub fn set_cleanup_timeout(&mut self, timeout: Duration) {
        self.cleanup_timeout = timeout;
    }

    /// Returns the parsed handover configuration.
    #[must_use]
    pub fn config(&self) -> &UpdateHandoverConfig {
        &self.config
    }

    /// Returns the readiness callback address.
    #[must_use]
    pub fn address(&self) -> &str {
        &self.address
    }

    /// Returns the readiness nonce.
    #[must_use]
    pub fn nonce(&self) -> &str {
        &self.nonce
    }

    /// Reports whether A can no longer fall back with the session's resume token:
    /// either A acknowledged `Committed` or A has exited.
    #[must_use]
    pub fn settled(&self) -> bool {
        self.confirmed.load(Ordering::Acquire) || *self.parent_gone_rx.borrow()
    }

    /// Marks the old process as exited (also called by [`Self::watch_parent`]).
    pub fn mark_parent_gone(&self) {
        let _ = self.parent_gone_tx.send(true);
    }

    /// Marks `Committed` as acknowledged (for tests).
    pub fn mark_confirmed_for_test(&self) {
        self.confirmed.store(true, Ordering::Release);
    }

    /// Sends one handover signal to A.
    pub async fn signal(&self, kind: HandoverSignal) -> Result<(), Error> {
        send_update_handover_signal(&self.address, &self.nonce, self.process_id, kind).await
    }

    /// Abandons the handover at most once. If A has already exited, stays open
    /// and visible for normal reconnect/sign-in; otherwise notifies A and quits.
    pub async fn abandon(&self, hooks: &dyn IncomingHandoverHooks) {
        if self.finalized.swap(true, Ordering::AcqRel) {
            return;
        }
        if *self.parent_gone_rx.borrow() {
            tracing::info!("update handover: previous process already exited; continuing normally");
            self.show_once(hooks);
            return;
        }
        if let Err(err) = self.signal(HandoverSignal::Abandoned).await {
            tracing::warn!(error = %err, "update handover: abandon signal failed");
        }
        // If A exited while Abandoned was in flight, stay open instead of leaving
        // both processes closed.
        if *self.parent_gone_rx.borrow() {
            tracing::info!(
                "update handover: previous process exited during abandon; continuing normally"
            );
            self.show_once(hooks);
            return;
        }
        hooks.quit();
    }

    /// Finishes the handover on B's side at most once: sends `Committed` (up to
    /// 3 attempts), shows B's window, and spawns cleanup of A's executable once
    /// A exits (within `cleanup_timeout`).
    pub async fn commit(self: &Arc<Self>, hooks: Arc<dyn IncomingHandoverHooks>) {
        if self.finalized.swap(true, Ordering::AcqRel) {
            return;
        }
        for _ in 0..3 {
            match self.signal(HandoverSignal::Committed).await {
                Ok(()) => {
                    self.confirmed.store(true, Ordering::Release);
                    break;
                }
                Err(err) => {
                    tracing::warn!(error = %err, "update handover: commit signal failed");
                }
            }
        }
        self.show_once(&*hooks);
        let this = Arc::clone(self);
        tokio::spawn(async move {
            let mut rx = this.parent_gone_rx.clone();
            let exited = if *rx.borrow() {
                true
            } else {
                tokio::time::timeout(this.cleanup_timeout, async {
                    while rx.changed().await.is_ok() {
                        if *rx.borrow() {
                            return true;
                        }
                    }
                    false
                })
                .await
                .unwrap_or(false)
            };
            if !exited {
                tracing::warn!(
                    "update handover: previous process still running; its executable is retained"
                );
                return;
            }
            this.register_hotkeys_once(&*hooks);
            this.remove_previous(&*hooks);
        });
    }

    /// Watches parent process A in the background and shows B's window whenever
    /// A exits (unless B is quitting), ensuring a handover process is never left
    /// hidden. Only a confirmed `Ok(())` exit marks parent gone.
    pub fn watch_parent<Fut>(
        self: &Arc<Self>,
        parent_wait: Fut,
        hooks: Arc<dyn IncomingHandoverHooks>,
    ) where
        Fut: Future<Output = Result<(), Error>> + Send + 'static,
    {
        let this = Arc::clone(self);
        tokio::spawn(async move {
            match parent_wait.await {
                Ok(()) => {
                    this.mark_parent_gone();
                    if !hooks.is_quitting() {
                        this.show_once(&*hooks);
                        this.register_hotkeys_once(&*hooks);
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "update handover: cannot watch the previous process; retaining unknown parent state"
                    );
                }
            }
        });
    }

    /// Removes A's backup executable using verified ownership checks against
    /// the authenticated replacement hash supplied by A in `UpdateHandoverConfig`.
    pub fn remove_previous(&self, hooks: &dyn IncomingHandoverHooks) {
        let Some(exe) = hooks
            .current_executable()
            .and_then(|p| canonical_executable(&p).ok())
        else {
            tracing::warn!("update handover: previous executable retained (unknown current exe)");
            return;
        };
        let Some(new_hash) = self.config.new_hash_bytes() else {
            tracing::warn!(
                "update handover: previous executable retained (missing authenticated replacement hash)"
            );
            return;
        };
        let Some(old_hash) = self.config.old_hash_bytes() else {
            return;
        };
        let backup = capture_update_backup(&exe, Path::new(&self.config.previous), old_hash);
        finish_update_backup_cleanup(&exe, new_hash, backup);
    }

    fn show_once(&self, hooks: &dyn IncomingHandoverHooks) {
        if !self.shown.swap(true, Ordering::AcqRel) {
            hooks.show_window();
        }
    }

    fn register_hotkeys_once(&self, hooks: &dyn IncomingHandoverHooks) {
        if !self.hotkeys_registered.swap(true, Ordering::AcqRel) {
            hooks.register_hotkeys();
        }
    }
}
